//! Each message from the server: what the session learns from it (the token, the
//! timings, the channels and their modes, the joins answered) and what it tells the app.

use super::state::{Joining, Rejoin, Shared, State};
use crate::LockOk as _;
use crate::config::Latency;
use crate::event::{Event, Talker};
use crate::framing::AudioFrame;
use crate::outbox::{Cmd, TalkId};
use idn_common::code::Code;
use idn_voice_audio::reason;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// How often a channel's joining again on a fresh session is tried once more where the
/// server refused it only for now ([`rejoin_wait`]); then it is forgotten.
const REJOIN_TRIES: u32 = 4;
/// The least wait before the first of these tries, the server being too busy to check the
/// password (`busy`), and too many tries from this address or a full channel (`too_many`:
/// the tries are counted over a minute). Each next wait is twice as long.
const REJOIN_BUSY: Duration = Duration::from_secs(1);
const REJOIN_TOO_MANY: Duration = Duration::from_secs(30);

/// How long to wait before joining a channel again whose joining again was refused with
/// `code`, for the `refused`th time (from 1): up to twice the least, so clients that all
/// came back at once don't try at once again. None: not tried again.
fn rejoin_wait(code: Option<&str>, refused: u32) -> Option<Duration> {
    let first = match code? {
        c if c == Code::Busy.as_str() => REJOIN_BUSY,
        c if c == Code::TooMany.as_str() => REJOIN_TOO_MANY,
        _ => return None,
    };
    if !(1..=REJOIN_TRIES).contains(&refused) {
        return None;
    }
    let least = first * 2u32.pow(refused - 1);
    Some(idn_nat::upgrade::spread(least, least))
}

impl Shared {
    /// `latency` and `frame_ms` of a `hello` or `settings` message, where given: the
    /// site's, for the next talk's frames where its channel has no mode of its own (the
    /// microphone's and the outbox's limits are set at the talk's start, `Client::talk`:
    /// a talk on keeps its length).
    fn learn_latency(&self, v: &Value) {
        let latency = v["latency"].as_str().and_then(Latency::from_name);
        let frame_ms = v["frame_ms"].as_u64();
        if latency.is_none() && frame_ms.is_none() {
            return;
        }
        let mut st = self.state.lock_ok();
        if let Some(l) = latency {
            st.latency = l;
        }
        if let Some(f) = frame_ms {
            st.frame_ms = frame_of(f);
        }
    }

    /// The server's `talking` on, with the talk's mode and frame length: where they aren't
    /// what the app's talk started with (a channel list not yet come), the microphone
    /// codes in the server's from now on.
    fn talking_sound(&self, v: &Value) {
        let Some(f) = v["frame_ms"].as_u64().map(frame_of) else {
            return;
        };
        let datagram =
            v["latency"].as_str().and_then(Latency::from_name) == Some(Latency::Datagram);
        let mut mic = self.mic.lock_ok();
        if self.state.lock_ok().talk.is_none() {
            return;
        }
        mic.set_frame_ms(f);
        self.outbox.lock_ok().set_frame_ms(f);
        self.path.lock_ok().datagram = datagram;
    }

    /// The server's `joined`: the app's join of `channel` is remembered (a channel the
    /// server joined it to of its own, with no join of the app's, isn't; nor one the app
    /// left since).
    fn on_joined(&self, channel: u32) {
        let mut st = self.state.lock_ok();
        if let Some(j) = Self::answered(&mut st, channel)
            && !j.cancelled
        {
            st.joined.insert(channel, j.cmd);
            st.rejoining.retain(|r| r.channel != channel);
        }
    }

    /// The server refused a join of `channel` (no such channel, a wrong password, no
    /// right, no room now): the oldest pending of it taken out, not remembered. One the
    /// library joined again on a fresh session, refused only for now, is tried again
    /// after a wait. (Every client of a site coming back at once, some were refused as
    /// busy and stayed out of their channel for good.)
    fn join_refused(&self, channel: u32, code: Option<&str>) {
        let mut st = self.state.lock_ok();
        let Some(j) = Self::answered(&mut st, channel) else {
            return;
        };
        // (Left since, or in it by another join meanwhile.)
        if j.cancelled || st.joined.contains_key(&channel) {
            return;
        }
        let Some(refused) = j.again.map(|n| n + 1) else {
            return;
        };
        if let Some(wait) = rejoin_wait(code, refused) {
            st.rejoining.retain(|r| r.channel != channel);
            st.rejoining.push(Rejoin {
                channel,
                cmd: j.cmd,
                refused,
                at: Instant::now() + wait,
            });
        }
    }

    /// When the next channel refused for now is to be joined again.
    pub(super) fn rejoin_at(&self) -> Option<Instant> {
        self.state.lock_ok().rejoining.iter().map(|r| r.at).min()
    }

    /// The channels whose wait is over at `now` joined again.
    pub(super) fn rejoin_due(&self, now: Instant) {
        // (The outbox's lock first, as everywhere.)
        let mut ob = self.outbox.lock_ok();
        let mut st = self.state.lock_ok();
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut st.rejoining)
            .into_iter()
            .partition(|r| r.at <= now);
        st.rejoining = later;
        for r in due {
            ob.push_cmd(Cmd::new(r.cmd.clone()));
            st.joining.push_back(Joining {
                channel: r.channel,
                cmd: r.cmd,
                cancelled: false,
                again: Some(r.refused),
            });
        }
        drop(st);
        drop(ob);
        self.out_ready.notify_one();
    }

    /// The oldest join of `channel` not yet answered, taken out: the one an answer naming
    /// `channel` is for (the server answers a session's commands in order).
    fn answered(st: &mut State, channel: u32) -> Option<Joining> {
        let k = st.joining.iter().position(|j| j.channel == channel)?;
        st.joining.remove(k)
    }

    /// A channel list (`hello`'s, `channels`): a channel remembered that is in it no
    /// longer (deleted, or no longer the session's to join) is forgotten.
    fn forget_unlisted(st: &mut State, channels: &Value) {
        let Some(list) = channels.as_array() else {
            return;
        };
        let listed: BTreeSet<u64> = list.iter().filter_map(|c| c["id"].as_u64()).collect();
        st.joined.retain(|c, _| listed.contains(&u64::from(*c)));
        st.rejoining
            .retain(|r| listed.contains(&u64::from(r.channel)));
    }

    /// The joins a session's `hello` asks for, put in front of the outbox (`fresh`: a new
    /// session, in no channel). A fresh session joins again every channel remembered (one
    /// refused for now and waiting for its next try too) and every join pending that no
    /// longer waits in the outbox (sent, its answer lost with the connection), each once,
    /// all pending again until answered; one waiting is sent in its turn. A resumed one kept its channels (`hello`'s `joined`): those it no
    /// longer has are forgotten, and a join pending that it has and that no longer
    /// waits is remembered.
    fn rejoin(&self, v: &Value, fresh: bool) {
        let mut ob = self.outbox.lock_ok();
        let mut st = self.state.lock_ok();
        if fresh {
            Self::forget_unlisted(&mut st, &v["channels"]);
            let listed: Option<BTreeSet<u64>> = v["channels"]
                .as_array()
                .map(|l| l.iter().filter_map(|c| c["id"].as_u64()).collect());
            let shown = |c: u32| listed.as_ref().is_none_or(|l| l.contains(&u64::from(c)));
            // Every join waiting in the outbox (unconfirmed ones put back by the reconnect
            // among them) taken out: the channels still meant are joined again once each,
            // in front of the held talk; a join the server refused meanwhile is not.
            ob.take_cmds(|c| serde_json::from_str::<Value>(c).is_ok_and(|v| v["t"] == "join"));
            // (Each counted afresh: how often it was refused for now on this session. The
            // app's own join not yet answered stays its own.)
            let joined = std::mem::take(&mut st.joined)
                .into_iter()
                .map(|(channel, cmd)| (channel, cmd, Some(0)));
            let waiting = std::mem::take(&mut st.rejoining)
                .into_iter()
                .map(|r| (r.channel, r.cmd, Some(0)));
            // (A join the app left since: not joined again.)
            let joining = std::mem::take(&mut st.joining)
                .into_iter()
                .filter(|j| !j.cancelled)
                .map(|j| (j.channel, j.cmd, j.again.map(|_| 0)));
            let mut again: VecDeque<Joining> = VecDeque::new();
            for (channel, cmd, tries) in joined.chain(waiting).chain(joining) {
                if shown(channel) && !again.iter().any(|a| a.channel == channel) {
                    again.push_back(Joining {
                        channel,
                        cmd,
                        cancelled: false,
                        again: tries,
                    });
                }
            }
            // A leave waiting of a channel joined again here: the app joined it after the
            // leave (else it wouldn't be joined again), so the leave mustn't follow the
            // join it is now behind.
            ob.take_cmds(|c| {
                serde_json::from_str::<Value>(c).is_ok_and(|v| {
                    v["t"] == "leave"
                        && v["channel"]
                            .as_u64()
                            .is_some_and(|n| again.iter().any(|j| u64::from(j.channel) == n))
                })
            });
            let cmds: Vec<String> = again.iter().map(|j| j.cmd.clone()).collect();
            st.joining = again;
            drop(st);
            if !cmds.is_empty() {
                ob.push_front_cmds(cmds);
            }
        } else if let Some(list) = v["joined"].as_array() {
            let has: BTreeSet<u64> = list.iter().filter_map(|j| j["channel"].as_u64()).collect();
            st.joined.retain(|c, _| has.contains(&u64::from(*c)));
            for r in std::mem::take(&mut st.rejoining) {
                if has.contains(&u64::from(r.channel)) {
                    st.joined.insert(r.channel, r.cmd);
                } else {
                    st.rejoining.push(r);
                }
            }
            let joining = std::mem::take(&mut st.joining);
            for j in joining {
                // (Still waiting to go: its answer comes in its turn.)
                if ob.queued_cmd(&j.cmd) {
                    st.joining.push_back(j);
                } else if j.cancelled {
                    // Sent, and left since: done with.
                } else if has.contains(&u64::from(j.channel)) {
                    st.joined.insert(j.channel, j.cmd);
                } else {
                    st.joining.push_back(j);
                }
            }
        }
    }

    /// The channels' ids and names, from a channel list.
    fn learn_channels(&self, channels: &Value) {
        let Some(list) = channels.as_array() else {
            return;
        };
        let named = list
            .iter()
            .filter_map(|c| {
                Some((
                    u32::try_from(c["id"].as_u64()?).ok()?,
                    c["name"].as_str().unwrap_or_default().to_owned(),
                ))
            })
            .collect();
        let mut st = self.state.lock_ok();
        // Each channel's mode and frame length (a list without them: the site's).
        let site = (st.latency, st.frame_ms);
        st.channel_sound = list
            .iter()
            .filter_map(|c| {
                let id = u32::try_from(c["id"].as_u64()?).ok()?;
                let latency = c["latency"].as_str().and_then(Latency::from_name);
                let frame = c["frame_ms"].as_u64().map(frame_of);
                Some((id, (latency.unwrap_or(site.0), frame.unwrap_or(site.1))))
            })
            .collect();
        st.channels = named;
        drop(st);
        self.talk_datagrams();
    }

    /// Talk `t` ended by the server for good: what waits of it goes (counted), and if the
    /// app still holds that talk (not a newer one) the microphone stops.
    fn talk_ended(&self, t: TalkId) {
        {
            let mut st = self.state.lock_ok();
            if st.talk.as_ref().is_some_and(|(id, _)| *id == t) {
                st.talk = None;
            } else {
                drop(st);
                self.outbox.lock_ok().end_talk(t);
                return;
            }
        }
        self.mic.lock_ok().clear();
        self.outbox.lock_ok().end_talk(t);
    }

    /// The server ended talk `t` while connected for a reason not the talk's own (no
    /// sound came during a dead zone, the link lost, a move between connections): its
    /// packets it dropped go again, the talk started again first; so is a talk the app
    /// still holds with none waiting. Otherwise the talk is over.
    fn talk_interrupted(&self, t: TalkId) {
        // (Only `t` itself: a newer talk the app started has its own start queued.)
        let held = self.held_talk().filter(|h| *h == t);
        let again = self.outbox.lock_ok().interrupted(t, held);
        if again {
            self.out_ready.notify_one();
        } else {
            self.talk_ended(t);
        }
    }

    /// A sound frame from the server.
    pub(super) fn on_sound(&self, b: &[u8]) {
        let Some(f) = AudioFrame::parse(b) else {
            return;
        };
        if f.talker != 0 && f.kind != 2 {
            let mut st = self.state.lock_ok();
            st.have.insert(f.talker, f.seq);
            st.heard.insert(f.talker, std::time::Instant::now());
            if st.have.len() > idn_voice_audio::have::MAX {
                // A talker restored from a saved `have` and not heard since goes first
                // (older than any heard: else the new talker went at once, and a resume
                // sent its talk again), then the least recently heard.
                let oldest = st
                    .have
                    .keys()
                    .find(|t| !st.heard.contains_key(*t))
                    .copied()
                    .or_else(|| st.heard.iter().min_by_key(|(_, at)| **at).map(|(t, _)| *t));
                if let Some(o) = oldest {
                    st.have.remove(&o);
                    st.heard.remove(&o);
                }
            }
        }
        // (An app that only talks: let go at once.)
        if self.cfg.listen {
            let key = (f.kind, f.talker, f.channel);
            crate::speaker::put(&self.speaker, key, f.seq, f.packet.to_vec());
        }
    }

    /// The jitter settings from `hello`'s `link` and each channel (a low-latency site's
    /// start comes in each channel's: as low as 10 ms).
    fn jitter_settings(&self, site: &Value, channels: &Value) {
        let site = (
            ms(site, idn_voice_audio::hello::JITTER_START_MS.name)
                .unwrap_or(idn_voice_audio::hello::JITTER_START_MS.default),
            ms(site, idn_voice_audio::hello::JITTER_MAX_MS.name)
                .unwrap_or(idn_voice_audio::hello::JITTER_MAX_MS.default),
        );
        let mut each = HashMap::new();
        for c in channels.as_array().into_iter().flatten() {
            if let Some(id) = c["id"].as_u64() {
                each.insert(
                    id as u32,
                    (
                        ms(c, "jitter_start_ms").unwrap_or(site.0),
                        ms(c, "jitter_max_ms").unwrap_or(site.1),
                    ),
                );
            }
        }
        self.speaker.lock_ok().set_limits(site, each);
    }

    /// A `settings` or `link` message's `link` block: the site's jitter settings where it
    /// gives them (the channels' own kept until a channel list comes).
    fn site_jitter(&self, link: &Value) {
        let mut sp = self.speaker.lock_ok();
        let (start, max) = sp.site_limits();
        let site = (
            ms(link, "jitter_start_ms").unwrap_or(start),
            ms(link, "jitter_max_ms").unwrap_or(max),
        );
        if site != (start, max) {
            sp.set_site_limits(site);
        }
    }

    /// A `hello`: the token, `have` afresh for a new session, the timings, the driver
    /// (`first`: the connection's first). (A held talk is started again by the outbox.)
    fn on_hello(&self, v: Value, first: bool, out: &mut Handled) {
        let resumed = v["resumed"].as_bool() == Some(true);
        let again;
        let driver_changed = {
            let mut st = self.state.lock_ok();
            st.hellos += 1;
            if let Some(t) = v["resume"].as_str() {
                st.token = Some(t.to_owned());
            }
            if first && !resumed {
                st.have.clear();
                st.heard.clear();
            }
            // A fresh session is in no channel: the app's are joined again, in front of
            // anything waiting (a held talk's start among it). A resumed one kept them
            // (those it no longer has forgotten). (Once the state's lock is let go: the
            // outbox's is taken first.)
            again = first && st.hellos > 1;
            st.link.update(&v["link"]);
            // (Where the link is, and what to pin there, only from a server pinned.)
            if st.pinned {
                self.learn_quic(&mut st, &v["link"]["quic"]);
            }
            let driver = v["me"]["driver"].clone();
            let driver = (!driver.is_null()).then_some(driver);
            let changed = st.hellos > 1 && driver != st.driver;
            st.driver = driver.clone();
            changed.then_some(driver)
        };
        // (A fresh session: a replay the old one was in is over, unsaid.)
        if first && !resumed {
            self.speaker.lock_ok().replay_ended();
        }
        if again {
            self.rejoin(&v, !resumed);
        }
        self.learn_latency(&v);
        self.learn_channels(&v["channels"]);
        self.jitter_settings(&v["link"], &v["channels"]);
        self.data_feature(&v["features"]);
        self.data_limits(&v["link"], true);
        out.hello = true;
        self.emit(Event::Hello { resumed, hello: v });
        if let Some(driver) = driver_changed {
            self.emit(Event::Driver { driver });
        }
    }

    /// One JSON message from the server.
    pub(super) fn on_json(&self, text: &str, first: bool) -> Handled {
        let mut out = Handled::default();
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return out;
        };
        let channel = v["channel"].as_u64().unwrap_or(0) as u32;
        match v["t"].as_str().unwrap_or_default() {
            "hello" => self.on_hello(v, first, &mut out),
            // The site's link changed (§V.14: QUIC turned on or off): the new `link`
            // block, as `hello` gives it. With QUIC offered again, a session on the
            // WebSocket tries it at its next `link_retry_s`.
            "link" => {
                {
                    let mut st = self.state.lock_ok();
                    st.link.update(&v["link"]);
                    if st.pinned {
                        self.learn_quic(&mut st, &v["link"]["quic"]);
                    }
                }
                self.site_jitter(&v["link"]);
                self.data_limits(&v["link"], false);
                out.hello = true;
                out.quic_offered = v["link"]["quic"].is_object();
            }
            "pong" => {
                let answered = self.outbox.lock_ok().pong();
                if let Some(ping) = answered {
                    self.uplink.lock_ok().pong(ping, Instant::now());
                }
            }
            "bye" => out.bye = Some(v["why"].as_str().unwrap_or("ended").to_owned()),
            "joined" => {
                self.on_joined(channel);
                self.emit(Event::Joined {
                    channel,
                    may_talk: v["may_talk"].as_bool().unwrap_or(false),
                })
            }
            // Out of a channel: the answer to the app's `leave` (its joins pending were
            // marked then), or taken out by the server (a join pending gets its own
            // answer): not joined again.
            "left" => {
                self.state.lock_ok().joined.remove(&channel);
                self.emit(Event::Left {
                    channel,
                    why: v["why"].as_str().unwrap_or_default().to_owned(),
                })
            }
            "talkers" => {
                let text = |v: &Value| v.as_str().map(str::to_owned);
                let talkers = v["talkers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| Talker {
                        sid: t["sid"].as_u64().unwrap_or(0) as u32,
                        name: t["name"].as_str().unwrap_or_default().to_owned(),
                        key: text(&t["key"]),
                        conversation: text(&t["conversation"]),
                        conversation_name: text(&t["conversation_name"]),
                    })
                    .collect();
                self.emit(Event::Talking { channel, talkers });
            }
            "talking" => {
                let on = v["on"].as_bool() == Some(true);
                let why = v["why"].as_str().map(str::to_owned);
                // Ended by the app itself: nothing to do. By a lost link, or no sound
                // while away: started again (the packets held go after it). By the
                // server otherwise (a time limit, taken…): the app's talk is over.
                match (on, why.as_deref()) {
                    (true, _) => {
                        self.talking_sound(&v);
                        let n = v["n"].as_u64().and_then(|n| u32::try_from(n).ok());
                        self.outbox.lock_ok().talking_on(n)
                    }
                    (false, None) => self.outbox.lock_ok().released(),
                    (false, Some(w)) if reason::talk::own(w) => self.outbox.lock_ok().released(),
                    (false, Some(w)) if reason::talk::interrupted(w) => {
                        // (None: the end of a talk before this connection's; nothing.)
                        let t = self.outbox.lock_ok().server_ended();
                        if let Some(t) = t {
                            self.talk_interrupted(t);
                        }
                    }
                    (false, Some(_)) => {
                        let t = self.outbox.lock_ok().server_ended();
                        if let Some(t) = t {
                            self.talk_ended(t);
                        }
                    }
                }
                self.emit(Event::Talk { on, why });
            }
            // Half duplex, someone has the floor: the start refused.
            "busy" => {
                let t = self.outbox.lock_ok().refused();
                if let Some(t) = t {
                    self.talk_ended(t);
                }
                self.emit(Event::Talk {
                    on: false,
                    why: Some("busy".into()),
                });
                self.emit(Event::Other(v));
            }
            // Dispatch took the floor (a `talking` off follows or came: whichever first).
            "taken" => {
                let t = self.outbox.lock_ok().server_ended();
                if let Some(t) = t {
                    self.talk_ended(t);
                }
                self.emit(Event::Other(v));
            }
            // A replay's last frame: the next replay's numbers start again.
            "replay_end" => {
                self.speaker.lock_ok().replay_ended();
                self.emit(Event::Other(v));
            }
            "message" => self.emit(Event::Message(v["message"].clone())),
            "sos" | "sos_sent" | "sos_ack" => self.emit(Event::Sos(v)),
            "data" | "data_answer" | "data_part" => self.on_data(&v),
            // What is on for this session changed.
            "features" => {
                self.data_feature(&v);
                self.emit(Event::Other(v));
            }
            // (A request's: told to the one who asked.)
            "error" if self.on_data_error(&v) => {}
            "error" => {
                let what = v["what"].as_str().map(str::to_owned);
                if what.as_deref() == Some("talk") {
                    let t = self.outbox.lock_ok().refused();
                    if let Some(t) = t {
                        self.talk_ended(t);
                    }
                }
                let code = v["code"].as_str().map(str::to_owned);
                let channel = v["channel"].as_u64().and_then(|c| u32::try_from(c).ok());
                if what.as_deref() == Some("join")
                    && let Some(c) = channel
                {
                    self.join_refused(c, code.as_deref());
                }
                self.emit(Event::Error {
                    what,
                    error: v["error"].as_str().unwrap_or_default().to_owned(),
                    code,
                    channel,
                });
            }
            "channels" => {
                let (start, max) = self.speaker.lock_ok().site_limits();
                let site = json!({"jitter_start_ms": start, "jitter_max_ms": max});
                self.learn_channels(&v["channels"]);
                Self::forget_unlisted(&mut self.state.lock_ok(), &v["channels"]);
                self.jitter_settings(&site, &v["channels"]);
                self.emit(Event::Other(v));
            }
            // The site's settings changed: the latency mode and frame length for the next
            // talk (and the channels' jitter settings, where it gives them).
            "settings" => {
                self.learn_latency(&v);
                self.talk_datagrams();
                if v["link"].is_object() {
                    {
                        let mut st = self.state.lock_ok();
                        st.link.update(&v["link"]);
                        if st.pinned {
                            self.learn_quic(&mut st, &v["link"]["quic"]);
                        }
                    }
                    // The site's jitter start (lower in `low` and `datagram`): for every
                    // stream, a call's and a talk to a person's (channel 0) too.
                    self.site_jitter(&v["link"]);
                    self.data_limits(&v["link"], false);
                    out.quic_offered = v["link"]["quic"].is_object();
                }
                if v["channels"].is_array() {
                    let (start, max) = self.speaker.lock_ok().site_limits();
                    let site = json!({"jitter_start_ms": start, "jitter_max_ms": max});
                    self.learn_channels(&v["channels"]);
                    self.jitter_settings(&site, &v["channels"]);
                }
                out.hello = true;
                self.emit(Event::Other(v));
            }
            _ => self.emit(Event::Other(v)),
        }
        out
    }
}

/// What handling a message asks of the connection (`drive`).
#[derive(Default)]
pub(crate) struct Handled {
    /// The server ended the session (`bye`).
    pub bye: Option<String>,
    /// A `hello` or `link` came (timings may have changed).
    pub hello: bool,
    /// A `link` message offered QUIC (the site turned it on again).
    pub quic_offered: bool,
}

/// A frame length as the server gives it: one of [`crate::FRAME_MS_CHOICES`], else the
/// standard one.
fn frame_of(ms: u64) -> u32 {
    crate::FRAME_MS_CHOICES
        .into_iter()
        .find(|f| u64::from(*f) == ms)
        .unwrap_or(crate::FRAME_MS_CHOICES[0])
}

/// A jitter setting, ms, held to 10 ms – 20 s.
fn ms(v: &Value, k: &str) -> Option<u32> {
    v[k].as_u64().map(|n| n.clamp(10, 20_000) as u32)
}

#[cfg(test)]
mod tests;
