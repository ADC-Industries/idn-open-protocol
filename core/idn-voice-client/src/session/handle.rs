//! Each message from the server: what the session learns from it (the token, the
//! timings, the channels and their modes, the joins answered) and what it tells the app.

use super::state::{Joining, Shared, State};
use crate::LockOk as _;
use crate::config::Latency;
use crate::event::{Event, Talker};
use crate::framing::AudioFrame;
use crate::outbox::TalkId;
use idn_voice_audio::reason;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};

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
        }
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
    }

    /// The joins a session's `hello` asks for, put in front of the outbox (`fresh`: a new
    /// session, in no channel). A fresh session joins again every channel remembered and
    /// every join pending that no longer waits in the outbox (sent, its answer lost with
    /// the connection), each once, all pending again until answered; one waiting is sent
    /// in its turn. A resumed one kept its channels (`hello`'s `joined`): those it no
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
            let joined = std::mem::take(&mut st.joined);
            // (A join the app left since: not joined again.)
            let joining = std::mem::take(&mut st.joining)
                .into_iter()
                .filter(|j| !j.cancelled)
                .map(|j| (j.channel, j.cmd));
            let mut again: VecDeque<Joining> = VecDeque::new();
            for (channel, cmd) in joined.into_iter().chain(joining) {
                if shown(channel) && !again.iter().any(|a| a.channel == channel) {
                    again.push_back(Joining {
                        channel,
                        cmd,
                        cancelled: false,
                    });
                }
            }
            // A leave waiting of a channel joined again here: the app joined it after the
            // leave (else it wouldn't be joined again), so the leave mustn't follow the
            // join it is now behind (bug run 2026-12).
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
                // sent its talk again; bug run 2026-12), then the least recently heard.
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
            self.speaker
                .lock_ok()
                .put((f.kind, f.talker, f.channel), f.seq, f.packet.to_vec());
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
        if again {
            self.rejoin(&v, !resumed);
        }
        self.learn_latency(&v);
        self.learn_channels(&v["channels"]);
        self.jitter_settings(&v["link"], &v["channels"]);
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
                out.hello = true;
                out.quic_offered = v["link"]["quic"].is_object();
            }
            "pong" => out.pong = self.outbox.lock_ok().pong().map(|(_, bytes)| bytes),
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
                let talkers = v["talkers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|t| Talker {
                        sid: t["sid"].as_u64().unwrap_or(0) as u32,
                        name: t["name"].as_str().unwrap_or_default().to_owned(),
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
            "error" => {
                let what = v["what"].as_str().map(str::to_owned);
                if what.as_deref() == Some("talk") {
                    let t = self.outbox.lock_ok().refused();
                    if let Some(t) = t {
                        self.talk_ended(t);
                    }
                }
                // A join refused (no such channel, a wrong password, no right): the
                // oldest pending of the channel it names, not joined again.
                if what.as_deref() == Some("join")
                    && let Some(c) = v["channel"].as_u64().and_then(|c| u32::try_from(c).ok())
                {
                    Self::answered(&mut self.state.lock_ok(), c);
                }
                self.emit(Event::Error {
                    what,
                    error: v["error"].as_str().unwrap_or_default().to_owned(),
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
    /// A `pong` came (the oldest ping answered): the bytes written up to that ping.
    pub pong: Option<u64>,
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
mod tests {
    use super::*;
    use crate::conn::LinkTarget;
    use crate::outbox::Item;
    use crate::Config;
    use std::time::Duration;
    use tokio::sync::watch;

    fn shared(cfg: &str) -> Shared {
        let mut cfg = Config::from_json(cfg).unwrap();
        cfg.check().unwrap();
        Shared::new(cfg, Box::new(|_| {}), watch::channel(false).0)
    }

    #[test]
    fn hello_and_settings_say_the_latency_and_frame_length() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "latency": "low", "frame_ms": 10,
                    "channels": [{"id": 4, "name": "Desk", "jitter_start_ms": 10}]})
            .to_string(),
            true,
        );
        {
            let st = sh.state.lock_ok();
            assert_eq!((st.latency, st.frame_ms), (Latency::Low, 10));
            assert_eq!(st.channels, [(4, "Desk".to_owned())]);
        }
        assert!(!sh.path.lock_ok().datagram);
        // The outbox's frame length is a talk's, set at its start: not yet.
        assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_millis(5));
        // A talk held (an all-call: the site's mode); datagrams follow its mode.
        sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "all": true})));
        sh.on_json(
            &json!({"t": "settings", "latency": "datagram", "frame_ms": 10,
                    "link": {"jitter_start_ms": 20, "jitter_max_ms": 1000}})
            .to_string(),
            false,
        );
        assert!(sh.path.lock_ok().datagram);
        // The link block's jitter settings for every stream (a call's too).
        assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000));
        // Never connected (so not over QUIC): the reliable way, held while away.
        sh.send_mic(1, &[0xf8, 1, 2]);
        assert_eq!(sh.outbox.lock_ok().held(), 1, "held while away");
        // Last on QUIC: dropped while away, not held.
        sh.path.lock_ok().quic_last = true;
        sh.send_mic(1, &[0xf8, 1, 2]);
        let ob = sh.outbox.lock_ok();
        assert_eq!((ob.held(), ob.dropped), (1, 1));
        drop(ob);
        sh.path.lock_ok().quic_last = false;
        sh.on_json(
            &json!({"t": "settings", "latency": "standard", "frame_ms": 20}).to_string(),
            false,
        );
        sh.send_mic(1, &[0xf8, 1, 2]);
        assert_eq!(sh.outbox.lock_ok().held(), 2, "held while away");
        assert_eq!(sh.state.lock_ok().frame_ms, 20);
        assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000), "kept");
        assert!(!sh.path.lock_ok().datagram);
    }

    /// A channel's own mode (its list entry's `latency` and `frame_ms`): a talk there is
    /// coded in its frames and sent as datagrams where it is `datagram`, whatever the
    /// site's; the server's `talking` has the last word on the frame length.
    #[test]
    fn a_channel_s_own_mode_is_its_talks() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "latency": "standard", "frame_ms": 20,
                    "channels": [{"id": 4, "name": "Fast", "latency": "datagram",
                                  "frame_ms": 10},
                                 {"id": 5, "name": "Plain"}]})
            .to_string(),
            true,
        );
        {
            let st = sh.state.lock_ok();
            let talk = |c: u32| json!({"t": "talk", "on": true, "channel": c});
            assert_eq!(st.sound_for(&talk(4)), (Latency::Datagram, 10));
            assert_eq!(st.sound_for(&talk(5)), (Latency::Standard, 20));
            assert_eq!(
                st.sound_for(&talk(9)),
                (Latency::Standard, 20),
                "not listed"
            );
            assert_eq!(st.talk_sound(), None);
        }
        // A talk into the fast channel: datagrams.
        sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "channel": 4})));
        sh.talk_datagrams();
        assert!(sh.path.lock_ok().datagram);
        // Its mode taken off (the channel now the site's): reliable at once.
        sh.on_json(
            &json!({"t": "channels", "channels": [{"id": 4, "name": "Fast",
                    "latency": "standard", "frame_ms": 20}]})
            .to_string(),
            false,
        );
        assert!(!sh.path.lock_ok().datagram);
        // The server's `talking` names the frame length: the outbox paces by it.
        sh.on_json(
            &json!({"t": "talking", "on": true, "n": 1, "latency": "low", "frame_ms": 10})
                .to_string(),
            false,
        );
        assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_micros(2500));
        assert!(!sh.path.lock_ok().datagram);
    }

    /// A channel is remembered once the server says `joined`; one refused is not, nor
    /// one no longer listed; a fresh session joins the remembered ones again, once each
    /// (not those still waiting to go); a resumed one keeps those it still has.
    #[test]
    fn joins_are_remembered_as_the_server_answers_them() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"},
                          {"id": 5, "name": "Gate"}]);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
            true,
        );
        let join = |c: u32| json!({"t": "join", "channel": c});
        sh.join(3, &join(3));
        sh.join(9, &join(9));
        sh.join(4, &join(4));
        // All three sent.
        {
            let mut ob = sh.outbox.lock_ok();
            while ob.front().is_some() {
                ob.sent();
            }
            ob.ping(tokio::time::Instant::now(), 0);
            let _ = ob.pong();
        }
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        sh.on_json(
            &json!({"t": "error", "what": "join", "channel": 9, "error": "no such channel"})
                .to_string(),
            false,
        );
        sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
        {
            let st = sh.state.lock_ok();
            assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [3, 4]);
            assert!(st.joining.is_empty());
        }
        // Channel 4 deleted: forgotten.
        sh.on_json(
            &json!({"t": "channels", "channels": [{"id": 3, "name": "Crew"},
                                                  {"id": 5, "name": "Gate"}]})
            .to_string(),
            false,
        );
        // A join of the app's waits when a fresh session starts: sent once, in its turn.
        sh.join(5, &join(5));
        sh.on_json(
            &json!({"t": "hello", "sid": 2, "channels": list}).to_string(),
            true,
        );
        let mut sent = Vec::new();
        {
            let mut ob = sh.outbox.lock_ok();
            while let Some(Item::Cmd(c)) = ob.front().cloned() {
                sent.push(c.json);
                ob.sent();
            }
        }
        assert_eq!(sent, [join(3).to_string(), join(5).to_string()]);
        // Pending again until answered.
        assert!(sh.state.lock_ok().joined.is_empty());
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        sh.on_json(&json!({"t": "joined", "channel": 5}).to_string(), false);
        // Resumed without channel 5 (taken out meanwhile): 5 forgotten.
        sh.on_json(
            &json!({"t": "hello", "sid": 2, "resumed": true, "channels": list,
                    "joined": [{"channel": 3, "may_talk": true}]})
            .to_string(),
            true,
        );
        assert_eq!(
            sh.state
                .lock_ok()
                .joined
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [3]
        );
        assert_eq!(sh.outbox.lock_ok().waiting(), 0, "nothing joined again");
    }

    /// A join refused names its channel: the app's pending join of that channel is the
    /// one taken out, never another's. Join A, join B, leave A, A refused: B is still
    /// remembered at its `joined` (the oldest pending was taken, B's, and B was never
    /// joined again on a fresh session). A join left before its answer is not remembered.
    #[test]
    fn a_refused_join_takes_out_its_own_channel_only() {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"}]);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
            true,
        );
        let join = |c: u32| json!({"t": "join", "channel": c});
        sh.join(3, &join(3));
        sh.join(4, &join(4));
        sh.left(3);
        sh.on_json(
            &json!({"t": "error", "what": "join", "channel": 3, "error": "the channel is full"})
                .to_string(),
            false,
        );
        sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
        {
            let st = sh.state.lock_ok();
            assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [4]);
            assert!(st.joining.is_empty());
        }
        // Joined and left before the answer came: answered, not remembered.
        sh.join(3, &join(3));
        sh.left(3);
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        // The server's `left` (the answer to the leave) touches no pending join.
        sh.join(3, &join(3));
        sh.on_json(
            &json!({"t": "left", "channel": 3, "why": "left"}).to_string(),
            false,
        );
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        let st = sh.state.lock_ok();
        assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [3, 4]);
        assert!(st.joining.is_empty());
    }

    /// Joined, then left and joined again while the link was down: a fresh session joins
    /// the channel again and doesn't leave it after (bug run 2026-12).
    #[test]
    fn a_leave_then_a_join_while_away_ends_joined_on_a_fresh_session() {
        use crate::outbox::Cmd;
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"}]);
        sh.on_json(
            &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
            true,
        );
        let join = |c: u32| json!({"t": "join", "channel": c});
        let leave = |c: u32| json!({"t": "leave", "channel": c});
        sh.join(3, &join(3));
        sh.join(4, &join(4));
        {
            let mut ob = sh.outbox.lock_ok();
            while ob.front().is_some() {
                ob.sent();
            }
            ob.ping(tokio::time::Instant::now(), 0);
            let _ = ob.pong();
        }
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
        sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
        // Away: leave 3 then join 3 again (as Client::leave and join do); leave 4.
        sh.left(3);
        sh.outbox.lock_ok().push_cmd(Cmd::new(leave(3).to_string()));
        sh.join(3, &join(3));
        sh.left(4);
        sh.outbox.lock_ok().push_cmd(Cmd::new(leave(4).to_string()));
        sh.on_json(
            &json!({"t": "hello", "sid": 2, "channels": list}).to_string(),
            true,
        );
        let mut sent = Vec::new();
        {
            let mut ob = sh.outbox.lock_ok();
            while let Some(Item::Cmd(c)) = ob.front().cloned() {
                sent.push(c.json);
                ob.sent();
            }
        }
        assert_eq!(sent, [join(3).to_string(), leave(4).to_string()]);
    }

    /// A full `have` restored from a saved resume: a new talker is kept, one restored and
    /// not heard since goes in its place (bug run 2026-12).
    #[test]
    fn a_new_talker_is_kept_in_a_full_restored_have() {
        let max = idn_voice_audio::have::MAX as u32;
        let have = idn_voice_audio::have::format((0..max).map(|t| (t + 1, 7)));
        let sh = shared(
            &json!({"credential": "c", "urls": ["https://h/voice"], "listen": false,
                    "resume": "tok", "have": have})
            .to_string(),
        );
        assert_eq!(sh.state.lock_ok().have.len(), max as usize);
        let frame = |talker: u32, seq: u32| {
            crate::AudioFrame {
                kind: 1,
                talker,
                channel: 3,
                seq,
                packet: &[0xf8],
            }
            .to_bytes()
        };
        sh.on_sound(&frame(900, 1));
        sh.on_sound(&frame(900, 2));
        let st = sh.state.lock_ok();
        assert_eq!(st.have.len(), max as usize);
        assert_eq!(st.have.get(&900), Some(&2));
    }

    #[test]
    fn hello_says_where_the_link_is_and_its_certificate() {
        let sh = shared(
            r#"{"credential": "c", "urls": ["https://10.0.0.5:29203/voice", "https://[fd00::5]:29203/voice"]}"#,
        );
        assert_eq!(sh.quic_target(), None, "no address, no pin yet");
        let hello = |quic: Value| {
            json!({"t": "hello", "sid": 1, "resume": "t1", "link": {"quic": quic}}).to_string()
        };
        let offer = || {
            json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                   "cert_sha256": "ab".repeat(32)})
        };
        // Over a connection not pinned (plain, or a public authority's certificate):
        // nothing learnt.
        sh.on_json(&hello(offer()), true);
        assert_eq!(sh.quic_target(), None);
        sh.state.lock_ok().pinned = true;
        sh.on_json(
            &hello(
                json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                          "cert_sha256": "ab".repeat(32)}),
            ),
            true,
        );
        assert_eq!(
            sh.quic_target(),
            Some(LinkTarget {
                addrs: vec![
                    "10.0.0.5:29203".into(),
                    "[fd00::5]:29203".into(),
                    "voice.example.com:29203".into()
                ],
                pin: [0xab; 32],
            })
        );
        assert_eq!(sh.state.lock_ok().token.as_deref(), Some("t1"));
        // The site turned it off.
        sh.on_json(&hello(Value::Null), false);
        assert_eq!(sh.quic_target(), None);
        // A configured pin is never replaced by hello's.
        let mine = shared(
            r#"{"credential": "c", "urls": ["https://h/voice"], "link_cert_sha256": "CDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCD"}"#,
        );
        mine.state.lock_ok().pinned = true;
        mine.on_json(&hello(offer()), true);
        assert_eq!(mine.quic_target().unwrap().pin, [0xcd; 32]);
        // A WebSocket-only client never tries it.
        let ws = shared(
            r#"{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB", "transport": "websocket"}"#,
        );
        assert_eq!(ws.quic_target(), None);
    }

    /// The site turned QUIC off (`bye` "QUIC is off on this site", or `quic: null`): a
    /// client that can use the WebSocket stops trying QUIC until it is offered again; a
    /// QUIC-only client has no WebSocket to hear that on, so it keeps trying QUIC.
    #[test]
    fn a_quic_only_client_keeps_trying_quic_after_the_site_turns_it_off() {
        let pin = "AB".repeat(32);
        let only = shared(&format!(
            r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "quic"}}"#
        ));
        let auto = shared(&format!(
            r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}"}}"#
        ));
        for sh in [&only, &auto] {
            assert!(sh.quic_target().is_some());
            // As drive does on the `bye`.
            sh.state.lock_ok().link.quic = false;
        }
        assert_eq!(
            only.quic_target(),
            Some(LinkTarget {
                addrs: vec!["h:1".into()],
                pin: [0xab; 32],
            })
        );
        assert_eq!(auto.quic_target(), None);
        // The same from a `link` message saying `quic: null`.
        let l = json!({"t": "link", "link": {"quic": null}}).to_string();
        only.state.lock_ok().link.quic = true;
        only.on_json(&l, false);
        assert!(!only.state.lock_ok().link.quic);
        assert!(only.quic_target().is_some());
    }

    /// `has_quic_target` (the session loop's, nothing copied) says what `quic_target` does:
    /// no pin, no address, the site's QUIC off, a WebSocket-only or QUIC-only client.
    #[test]
    fn has_quic_target_agrees_with_quic_target() {
        let pin = "AB".repeat(32);
        let agree = |sh: &Shared| assert_eq!(sh.has_quic_target(), sh.quic_target().is_some());
        let none = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        agree(&none);
        assert!(!none.has_quic_target());
        // A pin learnt with no address, then an address.
        none.state.lock_ok().quic_pin = Some([0xab; 32]);
        agree(&none);
        none.state.lock_ok().quic_addrs = vec!["h:1".into()];
        agree(&none);
        assert!(none.has_quic_target());
        for cfg in [
            r#"{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"]}"#.to_owned(),
            format!(
                r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}"}}"#
            ),
            format!(
                r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "websocket"}}"#
            ),
            format!(
                r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "quic"}}"#
            ),
        ] {
            let sh = shared(&cfg);
            agree(&sh);
            // The site turned QUIC off.
            sh.state.lock_ok().link.quic = false;
            agree(&sh);
        }
    }
}
