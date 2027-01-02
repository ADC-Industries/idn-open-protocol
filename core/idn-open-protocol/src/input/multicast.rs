//! Multicast for an input: joining, encrypted messages put in order, re-sends.

use super::*;
use crate::discovery::ifaces::{Returns, ipv4_multicast_interfaces};

/// The groups joined, as they are looked after.
pub(super) struct Joined {
    /// Nothing has come from them: since when something could have. `None` once it has.
    pub(super) silent: Option<Instant>,
    /// The pictures and the messages of sound the source had sent this input, as it last said
    /// (`stats/1`): what the input takes of them.
    sent: (u64, u64),
    /// The network cards they are joined on.
    cards: Returns,
}

/// Where the fault is looked for when nothing comes from the groups joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Doubt {
    /// With the groups: silent ones are given up.
    #[default]
    Groups,
    /// They were given up: whether anything comes without them is to be seen.
    Trying,
    /// With the source: nothing came without them either. Its groups aren't judged again
    /// until something has come, or it says that it sends
    /// ([`Worker::source_tells`]).
    Source,
}

impl Worker {
    /// Joins the groups of an `ndi_multicast_v2` announcement for the quality wanted now
    /// (§6.4.1), leaving the previous ones; kept to rejoin when the quality changes.
    pub(super) fn join_multicast(&mut self, xml: &str) {
        // The same groups at another quality (`LowBandwidth`): the ones joined stay until
        // the new ones are, so a join that fails loses nothing.
        let rejoin = self.session.multicast.is_some()
            && self.session.mc_announcement.as_deref() == Some(xml);
        self.session.mc_announcement = Some(xml.to_owned());
        let s = trx::parse_multicast_announcement(xml);
        let low = self.video.quality == "low";
        // Encrypted (§E.17.2): only on the session's link, with its keys.
        let encrypted = parse_element(xml).is_some_and(|e| e.attr("x_idn_mc") == Some("1"));
        let keys = self
            .session
            .mc_keys
            .clone()
            .filter(|k| self.session.link.is_some() && k.has_keys());
        let start = if encrypted && keys.is_none() {
            Err(io::Error::other(
                "encrypted multicast without keys from the link",
            ))
        } else {
            // The previous groups left first: both endpoints in the sound's group (same
            // port) delivered every sound message twice until the old one went.
            // Not for a rejoin: the old one goes as soon as the new one is in.
            if !rejoin {
                self.session.multicast = None;
            }
            trx::start_multicast(
                &s,
                low,
                self.cfg.interface,
                Limits::default(),
                self.intake.sink.clone(),
                keys.filter(|_| encrypted),
                self.queue.media_lost.clone(),
                !self.cfg.receive_video,
            )
        };
        match start {
            Ok(ep) => {
                let want = if low { "vmclq" } else { "vmchq" };
                let joined: Vec<String> = s
                    .iter()
                    .filter(|x| x.kind == want || x.kind == "amc")
                    .map(|x| format!("{} {}", x.kind, x.addr))
                    .collect();
                self.log(format!(
                    "joined {}multicast groups: {joined:?} (of {} announced)",
                    if encrypted { "encrypted " } else { "" },
                    s.len()
                ));
                self.session.multicast = Some(ep); // leaves the previous groups
                let cards: Vec<Ipv4Addr> = match self.cfg.interface {
                    Some(a) => vec![a],
                    None => ipv4_multicast_interfaces().iter().map(|i| i.addr).collect(),
                };
                let before = self.session.mc_joined.as_ref();
                self.session.mc_joined = Some(Joined {
                    silent: Some(Instant::now()),
                    sent: before.map_or((0, 0), |j| j.sent),
                    cards: Returns::watch(&cards),
                });
            }
            // Still in the groups of the quality before: kept.
            Err(e) if rejoin => self.emit(InputEvent::Error(format!(
                "multicast: joining the {} quality's groups failed ({e}); keeping the current",
                self.video.quality
            ))),
            // The sender sends this session's media to the groups only: without them the
            // input stayed connected with nothing. The session ends, and
            // the next ones ask for unicast for a while (the spec has no way to ask for it
            // within a session, §6.1).
            Err(e) => self.multicast_failed(&format!("multicast join failed: {e}")),
        }
    }

    /// The session's media doesn't come by multicast (`why`): it ends, and the next ones ask
    /// for unicast for a while.
    fn multicast_failed(&mut self, why: &str) {
        self.emit(InputEvent::Error(format!(
            "{why}; reconnecting without multicast"
        )));
        self.mc_failed = Some(Instant::now());
        self.end_session();
        self.pending_lost = Some(why.to_owned());
    }

    /// Looks after the groups joined: joined again once a network card they were joined on
    /// went away and came back, given up when nothing came from them within
    /// [`MULTICAST_SILENT`], and taken up again when nothing comes without them either.
    pub(super) fn look_after_groups(&mut self) {
        let tells = self.source_tells();
        let Some(j) = &mut self.session.mc_joined else {
            return self.look_without_groups();
        };
        if j.cards.came_back()
            && let Some(a) = self.session.mc_announcement.clone()
        {
            self.log("a network card came back: joining the multicast groups again");
            return self.join_multicast(&a);
        }
        // (A source on this machine hands its media over in memory.)
        if self.session.machine.is_none()
            && !(self.mc_doubt == Doubt::Source && tells)
            && j.silent.is_some_and(|t| t.elapsed() >= MULTICAST_SILENT)
        {
            self.multicast_failed(&format!(
                "nothing came by multicast within {} s of joining",
                MULTICAST_SILENT.as_secs()
            ));
            self.mc_doubt = Doubt::Trying;
        }
    }

    /// Whether the source says how many pictures and how much sound it sends this input
    /// (`stats/1`): its groups can then be judged once it starts.
    fn source_tells(&self) -> bool {
        self.session.ext.has("stats")
    }

    /// A session without groups after silent ones: when nothing comes for as long this way
    /// either, it is the source that sends nothing, and the input goes back to multicast.
    /// (One that started a minute later was received by unicast until the next session.)
    /// Only from a source that says when it starts ([`source_tells`](Self::source_tells)):
    /// any other stays without groups, which may not carry. (Back in them, one that started
    /// was never heard.)
    fn look_without_groups(&mut self) {
        if self.mc_doubt != Doubt::Trying
            || !self.source_tells()
            || self.conns.is_empty()
            || self.session.machine.is_some()
            || self.session.started.elapsed() < MULTICAST_SILENT
        {
            return;
        }
        self.mc_doubt = Doubt::Source;
        self.mc_failed = None;
        let why =
            "nothing comes without multicast either: the source sends nothing; back to multicast";
        self.log(why);
        self.end_session();
        self.pending_lost = Some(why.to_owned());
    }

    /// Pictures or sound came by `via`: from the groups, they carry; another way, the source
    /// isn't sending to them (yet).
    pub(super) fn group_heard(&mut self, via: &str) {
        self.mc_doubt = Doubt::Groups;
        if let Some(j) = &mut self.session.mc_joined
            && j.silent.is_some()
        {
            j.silent = (via != "multicast").then(Instant::now);
        }
    }

    /// The source has sent this input `pictures` and its groups `sounds` messages of sound so
    /// far: with nothing new of what the input takes, nothing is missing from the groups. A
    /// source that sent nothing and now does: they have their time from here. (`sounds`
    /// `None`: a source that doesn't count them. To an input for sound alone it says nothing
    /// then, and its groups are judged.)
    pub(super) fn group_sent(&mut self, pictures: u64, sounds: Option<u64>) {
        let video = self.cfg.receive_video;
        let sent = (if video { pictures } else { 0 }, sounds.unwrap_or(0));
        let says = video || sounds.is_some();
        if let Some(j) = &mut self.session.mc_joined {
            let none = says && std::mem::replace(&mut j.sent, sent) == sent;
            let starts = !none && self.mc_doubt == Doubt::Source;
            if starts {
                self.mc_doubt = Doubt::Groups;
            }
            if (none || starts) && j.silent.is_some() {
                j.silent = Some(Instant::now());
            }
        }
    }

    /// An encrypted multicast message, from the group or re-sent over the link
    /// (§E.17.4, §E.17.6): checked, put in order (asking for lost ones), then handled as
    /// media from multicast.
    pub(super) fn on_mc_message(&mut self, f: Frame, via: &'static str) {
        let Some(keys) = self
            .session
            .mc_keys
            .clone()
            .filter(|_| self.session.link.is_some())
        else {
            return;
        };
        let Some((&stream, msg)) = f.payload.split_first() else {
            return;
        };
        if stream as usize >= crate::mcast::STREAMS {
            return;
        }
        let Some((len, number)) = keys.check(stream, msg) else {
            return; // counted as rejected
        };
        let Ok(frame) = trx::parse_message_bytes(&msg[..len]) else {
            self.queue.mc_rejected.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if via == "repair" {
            self.stat(|s| s.mc_repaired += 1);
        }
        // Wait for re-sent messages about two round trips (at least 20 ms, at most 120).
        let rtt = self.queue.stats.lock_ok().rtt_ms.unwrap_or(1.0);
        let hold = Duration::from_secs_f64(((2.0 * rtt + 15.0).clamp(20.0, 120.0)) / 1000.0);
        let (ready, ask) = self.session.mc_seq[stream as usize].push(number, frame, hold);
        self.count_mc_lost(stream as usize);
        if let Some((from, count)) = ask {
            self.send_active(
                kind::CONTROL,
                &format!(r#"<x_idn_mc_resend stream="{stream}" from="{from}" count="{count}"/>"#),
            );
        }
        for fr in ready {
            self.mc_media(fr);
        }
    }

    /// Releases multicast messages whose wait for a lost one is over (§E.17.6).
    pub(super) fn expire_mc(&mut self) {
        let now = Instant::now();
        for i in 0..self.session.mc_seq.len() {
            let released = self.session.mc_seq[i].expire(now);
            self.count_mc_lost(i);
            for fr in released {
                self.mc_media(fr);
            }
        }
    }

    /// The messages of encrypted multicast stream `i` given up on since the last look, in
    /// the input's counters (§E.5).
    fn count_mc_lost(&mut self, i: usize) {
        let n = self.session.mc_seq[i].take_lost();
        if n > 0 {
            let kind = if i == usize::from(MC_AUDIO_STREAM) {
                MediaKind::Audio
            } else {
                MediaKind::Video
            };
            self.queue.media_lost.add(kind, n);
        }
    }

    pub(super) fn mc_media(&mut self, f: Frame) {
        self.group_heard("multicast");
        let received = Instant::now();
        match f.kind {
            kind::VIDEO => {
                self.queue.via.add("video", "multicast");
                self.on_video(f, "multicast", received)
            }
            kind::AUDIO => {
                self.queue.via.add("audio", "multicast");
                self.on_audio(f, "multicast", received)
            }
            _ => {}
        }
    }
}
