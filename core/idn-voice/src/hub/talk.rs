//! Talking: who talks where (the floor, priority, limits), and forwarding each talker's sound.

use super::*;
use crate::model::Feature;
use idn_voice_audio::reason;

impl Hub {
    /// Who talks in `channel` now, as `to` is told it, each `{sid, name, key}`: `key` who
    /// the talker is for good ([`Who::key`]: a site user's name, a handset's
    /// `handset:<id>` or `driver:<id>`), the same through renames and apart from a namesake; null for a
    /// guest or a program, which have none. Told to one that may not see keys
    /// ([`Self::sees_keys`]), every `key` is null. In a dispatch line each has its
    /// `conversation` and `conversation_name` too, and `to` is told of those it hears of
    /// ([`line::told`]) alone.
    pub(super) fn talkers_message(st: &State, channel: u32, to: &Who) -> Value {
        let talkers: Vec<Value> = Self::talks_in(st, channel)
            .filter(|(_, _, t)| line::told(&st.settings, to, channel, t.conversation_key()))
            .map(|(id, who, t)| {
                let known = Self::sees_keys(to) && who.user && who.feed.is_none();
                let mut v = json!({"sid": id, "name": who.name, "key": known.then(|| who.key())});
                line::tag(st, &mut v, channel, t.conversation.as_ref());
                v
            })
            .collect();
        json!({"t": "talkers", "channel": channel, "talkers": talkers})
    }

    /// The talks heard in `channel` now: whose, and what.
    fn talks_in(st: &State, channel: u32) -> impl Iterator<Item = (Sid, &Who, &Talk)> {
        st.sessions.iter().filter_map(move |(id, s)| {
            let t = s.talk.as_ref().filter(|t| t.is_in(channel))?;
            (t.target != Target::All || s.channels.get(&channel) == Some(&true))
                .then_some((*id, &s.who, t))
        })
    }

    /// Who talks in `channel` now, to its members: to those told of `changed`, the
    /// conversation of the talk that started or ended (none: everyone). In a dispatch line
    /// a driver isn't even told that something changed in another's.
    pub(super) fn send_talkers(st: &State, channel: u32, changed: Option<&str>) {
        // One for those who see the keys, one for guests: each made once. (With a
        // conversation among them, each listener's is their own.)
        let mut made: [Option<Value>; 2] = [None, None];
        let own = Self::talks_in(st, channel).any(|(_, _, t)| t.conversation.is_some());
        for s in st
            .sessions
            .values()
            .filter(|s| s.channels.contains_key(&channel))
            .filter(|s| line::told(&st.settings, &s.who, channel, changed))
        {
            if own {
                send(s, Self::talkers_message(st, channel, &s.who));
                continue;
            }
            let m = made[usize::from(Self::sees_keys(&s.who))]
                .get_or_insert_with(|| Self::talkers_message(st, channel, &s.who));
            send(s, m.clone());
        }
    }

    fn talkers_changed(st: &State, channels: &BTreeSet<u32>, conversation: Option<&str>) {
        for &c in channels {
            Self::send_talkers(st, c, conversation);
        }
    }

    /// The channels a talk reaches.
    fn talk_channels(s: &Session, target: &Target) -> BTreeSet<u32> {
        match target {
            Target::Channel(c) | Target::Driver(c, _) => [*c].into(),
            Target::All => s
                .channels
                .iter()
                .filter(|(_, talk)| **talk)
                .map(|(c, _)| *c)
                .collect(),
            _ => BTreeSet::new(),
        }
    }

    // ---- talking

    /// Starts `id` talking into `target`, the client's talk number `n` (`talk`'s `n`; 0:
    /// none given), which its datagrams carry and `talking` echoes (§V.14).
    /// Refused (`turned_off`) where voice is off for the talker, for the channel, or for
    /// the one person spoken to.
    pub fn talk_start(&self, id: Sid, target: Target, n: u32) -> Result<(), Refusal> {
        // Who takes an instant call, read before the hub's lock is taken: on Postgres it
        // is a round trip, and that lock carries every talker's sound.
        // Only where the answer will be used: a `talk` frame has no rate limit, so a
        // guest (whose call is refused anyway) must not make a store read of each one,
        // and answering back inside the window needs none. A setting changed between
        // this read and the lock below counts from the next call.
        let takes_instant = match &target {
            Target::User(name) => {
                let st = self.st.lock_ok();
                let wanted = st
                    .sessions
                    .get(&id)
                    .is_some_and(|s| s.who.user && !st.answering(&s.who, name));
                drop(st);
                wanted.then(|| {
                    let own = self.store.try_user_settings(name);
                    own.map(|s| s.instant_from)
                })
            }
            _ => None,
        };
        let mut st = self.st.lock_ok();
        self.talk_start_locked(&mut st, id, target, n, takes_instant)
    }

    /// [`talk_start`](Self::talk_start) under the hub's lock. `takes_instant`: who takes
    /// instant calls from the person spoken to, as read before it (none: read here if it
    /// comes to that).
    pub(super) fn talk_start_locked(
        &self,
        st: &mut State,
        id: Sid,
        target: Target,
        n: u32,
        takes_instant: Option<std::io::Result<InstantFrom>>,
    ) -> Result<(), Refusal> {
        if st.stopping {
            return Err(Code::NotRunning.why("Voice is stopping"));
        }
        {
            let Some(me) = st.sessions.get_mut(&id) else {
                return Err(gone());
            };
            let limit = me.who.feed.is_none().then_some(TALK_STARTS_PER_MINUTE);
            if !me.talks.allow(limit) {
                return Err(Code::TooMany.why("too many talk starts: wait a moment"));
            }
        }
        self.stop_talk_locked(st, id, reason::talk::REPLACED);
        let Some(s) = st.sessions.get(&id) else {
            return Err(gone());
        };
        let who = s.who.clone();
        Self::need(st, &who, target.channel(), Feature::Voice)?;
        let dispatch = is_dispatch(&who, &st.settings);
        let mut until = None;
        let mut users: Vec<String> = Vec::new();
        // An all-call's channels left out: another dispatcher talks there, and the site
        // doesn't let one cut the other off (each with that talker's name).
        let mut left_out: Vec<(u32, String)> = Vec::new();
        // In a dispatch line: whose conversation it is (none: an announcement).
        let mut conversation = None;
        match &target {
            Target::Channel(c) | Target::Driver(c, _) => {
                if s.channels.get(c) != Some(&true) {
                    return Err(Code::NotAllowed.why("you can't talk in this channel"));
                }
                let driver = match &target {
                    Target::Driver(_, key) => Some(key.as_str()),
                    _ => None,
                };
                conversation = line::conversation(st, &who, *c, driver)?;
                if let Some(key) = driver {
                    Self::need_voice_of(st, key)?;
                }
                if let Some(limit) = st.channels.get(c).and_then(Channel::half_duplex) {
                    // The channel's floor; in a dispatch line the conversation's own, and
                    // none for an announcement (drivers who talk then talk on).
                    let floor = (*c, conversation.as_ref().map(|x| x.key.clone()));
                    let kept = conversation.is_some() || !line::is_line(st, *c);
                    if kept
                        && let Some(&holder) = st.floor.get(&floor)
                        && holder != id
                        && st.sessions.contains_key(&holder)
                    {
                        if !dispatch || kept_by_dispatch(st, holder) {
                            let by = st.sessions[&holder].who.name.clone();
                            let mut m = json!({"t": "busy", "channel": c, "by": by});
                            line::tag(st, &mut m, *c, conversation.as_ref());
                            send(s, m);
                            return Err(Code::Busy.why("busy"));
                        }
                        // Priority: the floor taken from the other.
                        self.stop_talk_locked(st, holder, reason::talk::TAKEN);
                        if let Some(h) = st.sessions.get(&holder) {
                            let mut m = json!({"t": "taken", "channel": c, "by": who.name});
                            line::tag(st, &mut m, *c, conversation.as_ref());
                            send(h, m);
                        }
                    }
                    if kept {
                        st.floor.insert(floor, id);
                    }
                    if limit > 0 {
                        until = Some(Instant::now() + Duration::from_secs(limit as u64));
                    }
                }
            }
            Target::All => {
                if !dispatch {
                    return Err(Code::NotAllowed.why("all-call is for dispatch"));
                }
                let mut chans = Self::talk_channels(s, &target);
                // (The channels with their voice off aren't reached; with no other, why.)
                let one = chans.first().copied();
                chans.retain(|c| Self::on(st, &who, Some(*c), Feature::Voice));
                if chans.is_empty() && one.is_some() {
                    Self::need(st, &who, one, Feature::Voice)?;
                }
                // (A dispatch line it reaches as an announcement: it has no floor there.)
                let one_floor = |c: &u32| {
                    let c = st.channels.get(c)?;
                    c.half_duplex().filter(|_| !c.dispatch_line)
                };
                left_out = chans
                    .iter()
                    .filter_map(|c| {
                        one_floor(c)?;
                        let holder = st.floor.get(&(*c, None)).filter(|h| **h != id)?;
                        kept_by_dispatch(st, *holder)
                            .then(|| (*c, st.sessions[holder].who.name.clone()))
                    })
                    .collect();
                chans.retain(|c| !left_out.iter().any(|(l, _)| l == c));
                // (Nowhere else to talk: busy, as in one channel.)
                if chans.is_empty()
                    && let Some((c, by)) = left_out.first()
                {
                    send(s, json!({"t": "busy", "channel": c, "by": by}));
                    return Err(Code::Busy.why("busy"));
                }
                let floors: Vec<u32> = chans
                    .iter()
                    .copied()
                    .filter(|c| one_floor(c).is_some())
                    .collect();
                for c in floors {
                    if let Some(&holder) = st.floor.get(&(c, None))
                        && holder != id
                    {
                        self.stop_talk_locked(st, holder, reason::talk::TAKEN);
                        if let Some(h) = st.sessions.get(&holder) {
                            send(h, json!({"t": "taken", "channel": c, "by": who.name}));
                        }
                    }
                    st.floor.insert((c, None), id);
                }
            }
            Target::User(name) => {
                if !who.user {
                    return Err(Code::NotAllowed.why("guests can't talk to a person"));
                }
                let me = who.key().to_owned();
                let answering = st.answering(&who, name);
                // Whom the talker's assignment lets it talk to (the site's program's);
                // answering back into talk just had from them is always allowed.
                if !answering && !people::reaches(st, &who, who.direct.talk_to, name) {
                    return Err(Code::NotAllowed.why("not allowed to talk to them directly"));
                }
                if !answering {
                    // `None` only where the answer window closed between the read above
                    // and this lock: read it here instead of refusing a call that is
                    // allowed. Rare, so the hub's lock is still off the store in practice.
                    // Fixed by the one spoken to's assignment, else their own setting.
                    let fixed = st
                        .sessions
                        .values()
                        .filter(|x| x.who.answers_to(name))
                        .find_map(|x| x.who.direct.instant_from);
                    // Theirs not readable now: refused for now, never the default (which
                    // let anyone through to who takes no such calls).
                    let own = || {
                        let own = self.store.try_user_settings(name);
                        own.map(|s| s.instant_from)
                    };
                    let takes = match fixed {
                        Some(fixed) => fixed,
                        None => takes_instant.unwrap_or_else(own).map_err(|_| {
                            Code::Busy
                                .why(format!("{name}'s settings can't be read now: try again"))
                        })?,
                    };
                    let allowed = match takes {
                        InstantFrom::Anyone => true,
                        InstantFrom::Dispatch => dispatch,
                        InstantFrom::Never => false,
                    };
                    if !allowed {
                        return Err(Code::NotAllowed.why(format!("{name} takes calls only")));
                    }
                }
                if !st.sessions.values().any(|x| x.who.answers_to(name)) {
                    return Err(Code::Conflict.why(format!("{name} isn't on")));
                }
                Self::need_voice_of(st, name)?;
                users.push(name.clone());
                st.answerable
                    .insert((name.clone(), me.clone()), Instant::now());
                for x in st.sessions.values().filter(|x| x.who.answers_to(name)) {
                    send(
                        x,
                        json!({"t": "instant", "from": me, "name": who.name, "on": true}),
                    );
                }
            }
            Target::Call(cid) => {
                let Some(c) = st.calls.get(cid) else {
                    return Err(Code::NotFound.why("no such call"));
                };
                if c.b.is_none() || (c.a != id && c.b != Some(id)) {
                    return Err(Code::Conflict.why("not in that call"));
                }
                let other = if c.a == id { c.b } else { Some(c.a) };
                if let Some(o) = other.and_then(|o| st.sessions.get(&o)) {
                    users.push(o.who.key().to_owned());
                }
            }
        }
        // Recordings: each recorded channel the talk reaches, or one for a person or call.
        // Their files are made and written by the hub's one writer thread: nothing here
        // waits for it, nor starts a thread (an all-call into N recorded channels: one
        // queued copy of each packet for its N files).
        let s = &st.sessions[&id];
        let mut recordings = Vec::new();
        let start_ms = now_ms();
        let mut chans = Self::talk_channels(s, &target);
        chans.retain(|c| {
            !left_out.iter().any(|(l, _)| l == c) && Self::on(st, &who, Some(*c), Feature::Voice)
        });
        let mut rec_targets: Vec<(Option<u32>, Vec<String>)> = chans
            .iter()
            .filter(|c| st.channels.get(c).is_some_and(|c| c.record))
            .map(|c| (Some(*c), Vec::new()))
            .collect();
        if !users.is_empty() {
            rec_targets.push((None, users.clone()));
        }
        // A guest's only up to the day's minutes, and not on a disk almost full (told of by
        // itself).
        if !who.user
            && who.feed.is_none()
            && let Some(c) = rec_targets.first().and_then(|(c, _)| *c)
        {
            let state = &mut *st;
            let had = state.sessions.get(&id).map_or(0, |s| s.guest_recorded);
            let off = guests::off(&state.settings);
            let over = state.guests_recorded.over(c, had, &state.settings);
            if off || over.is_some() || self.recorder.disk_low().is_some() {
                rec_targets.clear();
            }
            if let Some(which) = over.filter(|_| !off) {
                self.guests_unrecorded(&mut state.guests_recorded, which);
            }
        }
        for (channel, to) in rec_targets {
            let Ok(tid) = self.store.next_transmission() else {
                continue;
            };
            recordings.push(Transmission {
                id: tid,
                channel,
                to,
                from: who.name.clone(),
                from_id: who.ident.clone(),
                start_ms,
                end_ms: start_ms,
                frames: 0,
                handset: who.handset.as_ref().map(|h| h.name.clone()),
                handset_id: who.handset.as_ref().map(|h| h.id.clone()),
                conversation: conversation.as_ref().map(|c| c.key.clone()),
                conversation_name: conversation.as_ref().map(|c| c.name.clone()),
                ..Transmission::default()
            });
        }
        let rec = self.recorder.begin(&recordings);
        // (Those whose file the writer couldn't take: not recorded.)
        recordings.retain(|t| rec.as_ref().is_some_and(|r| r.ids().contains(&t.id)));
        // Its latency mode (§V.8): `talking` tells the client the frame length to code
        // it in.
        let latency = talk_latency(&st.settings, &st.channels, &target);
        if let Some(s) = st.sessions.get_mut(&id) {
            s.talk = Some(Talk {
                target: target.clone(),
                conversation: conversation.clone(),
                dispatch,
                started: Instant::now(),
                until,
                heard: None,
                recordings,
                rec,
                guest_ms: 0,
                guest_bytes: 0,
                n,
                up_seq: None,
                up_datagrams: false,
                up_streamed: 0,
                reach: if target == Target::All {
                    chans.clone()
                } else {
                    BTreeSet::new()
                },
            });
        }
        let key = conversation.as_ref().map(|c| c.key.as_str());
        Self::talkers_changed(st, &chans, key);
        if let Some(s) = st.sessions.get(&id) {
            let mut m = json!({"t": "talking", "on": true, "n": n,
                "latency": latency.as_str(), "frame_ms": latency.frame_ms()});
            if !left_out.is_empty() {
                let l = left_out
                    .iter()
                    .map(|(c, by)| json!({"channel": c, "by": by}));
                m["left_out"] = l.collect();
            }
            if let Some(c) = target.channel() {
                line::tag(st, &mut m, c, conversation.as_ref());
            }
            send(s, m);
        }
        let mut ev = json!({"event": "talk_start", "from": who.name, "target": target_json(st, &target), "time_ms": start_ms});
        // Who talks for good, as `talkers` gives it (null for a guest or a program).
        ev["key"] = json!((who.user && who.feed.is_none()).then(|| who.key()));
        if let Some(h) = &who.handset {
            ev["handset"] = json!(h.name);
        }
        if let Some(c) = target.channel() {
            line::tag(st, &mut ev, c, conversation.as_ref());
        }
        self.host.publish("events", &ev, false);
        Ok(())
    }

    pub fn talk_stop(&self, id: Sid) {
        let mut st = self.st.lock_ok();
        self.stop_talk_locked(&mut st, id, reason::talk::RELEASED);
    }

    /// At Voice's stop: every talk ended and no other started, and what was recorded
    /// finished: each recording's file closed with its last frame in it, and its entry
    /// written (or, the store not taking it, left waiting as ever). Whoever stops Voice
    /// calls this first: the hub itself may be held a little longer, by its routes in a
    /// server that stops after it. It waits for the disk and the store; with a store that
    /// doesn't answer, each file is whole and its note complete before the wait for the
    /// store, so the next start lists it whatever becomes of its entry. The clean-up ends too
    /// (waited for at most [`cleanup::STOP_WAIT`]).
    pub fn finish_recordings(&self) {
        let cleaning = self.cleaner.stop();
        {
            let mut st = self.st.lock_ok();
            st.stopping = true;
            let talking: Vec<Sid> = st
                .sessions
                .iter()
                .filter(|(_, s)| s.talk.is_some())
                .map(|(id, _)| *id)
                .collect();
            for id in talking {
                self.stop_talk_locked(&mut st, id, reason::talk::LEFT);
            }
            self.write_sos_locked(&mut st);
        }
        self.recorder.settle();
        // (The entries wait for their files, and this for the entries. One that can't be
        // written now has been told in the log, and its file is closed all the same.)
        let _ = self.store.flush();
        if let Some(c) = cleaning {
            c.wait();
        }
    }

    pub(super) fn stop_talk_locked(&self, st: &mut State, id: Sid, why: &str) {
        let Some(t) = st.sessions.get_mut(&id).and_then(|s| s.talk.take()) else {
            return;
        };
        let target = t.target.clone();
        let conversation = t.conversation.clone();
        let n = t.n;
        let chans = st
            .sessions
            .get(&id)
            .map(|s| Self::talk_channels(s, &target))
            .unwrap_or_default();
        let name = st
            .sessions
            .get(&id)
            .map(|s| s.who.name.clone())
            .unwrap_or_default();
        let handset = st
            .sessions
            .get(&id)
            .and_then(|s| s.who.handset.as_ref().map(|h| h.name.clone()));
        let key = st
            .sessions
            .get(&id)
            .map(|s| s.who.key().to_owned())
            .unwrap_or_default();
        // (The event's: as `talkers` gives it, null for a guest or a program.)
        let talker = st
            .sessions
            .get(&id)
            .filter(|s| s.who.user && s.who.feed.is_none())
            .map(|s| s.who.key().to_owned());
        self.finish_talk(t);
        // Every floor it holds (an all-call's in a channel it has left since too).
        st.floor.retain(|_, holder| *holder != id);
        if let Target::User(n) = &target {
            for x in st.sessions.values().filter(|x| x.who.answers_to(n)) {
                send(
                    x,
                    json!({"t": "instant", "from": key, "name": name, "on": false}),
                );
            }
        }
        let conversation = conversation.as_ref();
        Self::talkers_changed(st, &chans, conversation.map(|c| c.key.as_str()));
        if let Some(s) = st.sessions.get(&id) {
            let mut m = json!({"t": "talking", "on": false, "why": why, "n": n});
            if let Some(c) = target.channel() {
                line::tag(st, &mut m, c, conversation);
            }
            send(s, m);
        }
        let mut ev = json!({"event": "talk_end", "from": name, "key": talker, "target": target_json(st, &target), "why": why, "time_ms": now_ms()});
        if let Some(h) = handset {
            ev["handset"] = json!(h);
        }
        if let Some(c) = target.channel() {
            line::tag(st, &mut ev, c, conversation);
        }
        self.host.publish("events", &ev, false);
    }

    /// Ends a talk's recordings. Called under the hub's lock, so nothing here waits for
    /// the disk: the store's writer waits for each file and indexes the transmission
    /// only if its file holds frames (a file that couldn't be made is gone, never listed).
    pub(super) fn finish_talk(&self, t: Talk) {
        let end = now_ms();
        let Some(rec) = t.rec else {
            return;
        };
        // (`recordings` and the recorder's files are in the same order: those the writer
        // didn't take were left out of both at the talk's start.)
        for (mut tr, file) in t.recordings.into_iter().zip(rec.finish()) {
            debug_assert_eq!(tr.id, file.id());
            tr.end_ms = end;
            self.store
                .put_transmission_when_recorded(move || kept(tr, file.wait()));
        }
    }

    /// A talker's packet (from its WebSocket or IDN's link), to everyone it talks to.
    pub fn media_in(&self, id: Sid, data: &[u8]) {
        self.media_in_on(id, None, data)
    }

    /// [`media_in`](Self::media_in) from the WebSocket connection numbered `conn` (a
    /// connection a resumed handset has left talks for nobody).
    pub fn media_in_on(&self, id: Sid, conn: Option<u64>, data: &[u8]) {
        self.sound_in(id, conn, None, data)
    }

    /// A sound datagram from session `id`'s link connection numbered `conn` (§V.14): kind
    /// 2, the talk's number `n` (u32 LE), the client's packet number `seq` (u32 LE), the
    /// Opus packet. Taken only for the talk in progress with that number, in the
    /// `datagram` mode (its channel's), and not late or repeated; anything else is dropped
    /// and counted.
    pub(crate) fn datagram_in(&self, id: Sid, conn: u64, d: &[u8]) {
        // No `datagram` mode anywhere: dropped without the lock (the talk's mode checked
        // under it).
        if !self
            .datagrams_used
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.datagram_dropped();
            return;
        }
        let up = match d {
            [2, n0, n1, n2, n3, s0, s1, s2, s3, ..] => Some((
                u32::from_le_bytes([*n0, *n1, *n2, *n3]),
                u32::from_le_bytes([*s0, *s1, *s2, *s3]),
            )),
            _ => None,
        };
        match up {
            Some(up) => self.sound_in(id, Some(conn), Some(up), &d[9..]),
            None => self.datagram_dropped(),
        }
    }

    /// A talker's packet: from its stream (`up` none, reliable and in order), or a
    /// datagram's (`up`: its talk number and packet number).
    fn sound_in(&self, id: Sid, conn: Option<u64>, up: Option<(u32, u32)>, data: &[u8]) {
        // One Opus packet (1275 bytes at most; room for a feed's): a 64 KiB "packet" was
        // copied to every listener and written to the recordings.
        if data.is_empty() || data.len() > MAX_PACKET {
            if up.is_some() {
                self.datagram_dropped();
            }
            return;
        }
        let mut guard = self.st.lock_ok();
        let st = &mut *guard;
        let Some(s) = st.sessions.get_mut(&id) else {
            return;
        };
        if conn.is_some_and(|c| c != s.conn) {
            return;
        }
        let Some(t) = s.talk.as_mut() else {
            if up.is_some() {
                self.datagram_dropped();
            }
            return;
        };
        // Datagrams only for a talk in the `datagram` mode now (the rule against
        // unreliable voice holds in the others, whatever a client sends; a mode changed
        // during a talk counts at once).
        let datagrams = talk_latency(&st.settings, &st.channels, &t.target) == Latency::Datagram;
        if up.is_some() && !datagrams {
            self.datagram_dropped();
            return;
        }
        // (Before anyone's queue or a recording has it: large packets, many a second, filled
        // both.)
        let per_s = match s.who.feed {
            Some(_) => FEED_BYTES_PER_S,
            None => SOUND_BYTES_PER_S,
        };
        if !s.sound.allow(data.len(), per_s) {
            match up {
                Some(_) => self.datagram_dropped(),
                None => self.stream_sound_dropped(),
            }
            return;
        }
        // The packets the client numbered but that never came (lost datagrams): skipped
        // in the outgoing numbers too, so listeners' jitter buffers see them as a loss.
        let mut gap = 0;
        match up {
            Some((n, seq)) => {
                if n == 0 || n != t.n {
                    // Another talk's (one before, or one this talk replaced).
                    self.datagram_dropped();
                    return;
                }
                let missing = match t.up_seq {
                    Some(last) => {
                        let d = seq.wrapping_sub(last);
                        if d == 0 || d > u32::MAX / 2 {
                            // Late (behind one taken) or repeated.
                            self.datagram_dropped();
                            return;
                        }
                        d - 1
                    }
                    None => seq,
                };
                // (Stream packets that came since the last datagram filled part of it.)
                gap = missing.saturating_sub(t.up_streamed).min(MAX_SEQ_GAP);
                t.up_streamed = 0;
                t.up_datagrams = true;
                t.up_seq = Some(seq);
            }
            None if t.up_datagrams => t.up_streamed = t.up_streamed.saturating_add(1),
            None => t.up_seq = Some(t.up_seq.map_or(0, |l| l.wrapping_add(1))),
        }
        t.heard = Some(Instant::now());
        // One copy of the packet for every listener's queue and the recordings.
        let body: Arc<[u8]> = Arc::from(data);
        if let Some(r) = t.rec.as_mut() {
            r.frame(&body);
            // A guest's counts, and is recorded no further past the day's minutes.
            if !s.who.user
                && s.who.feed.is_none()
                && let Some(c) = t.target.channel()
            {
                t.guest_bytes += body.len() as u64;
                let ms = guests::talk_ms(t.started.elapsed(), t.guest_bytes);
                let more = ms.saturating_sub(t.guest_ms);
                t.guest_ms += more;
                s.guest_recorded += more;
                st.guests_recorded.add(c, more);
                let over = st.guests_recorded.over(c, s.guest_recorded, &st.settings);
                if let Some(which) = over {
                    self.unreach(t, c);
                    self.guests_unrecorded(&mut st.guests_recorded, which);
                }
            }
        }
        s.seq = s.seq.wrapping_add(gap).wrapping_add(1);
        let seq = s.seq;
        let target = t.target.clone();
        let conversation = t.conversation.as_ref().map(|c| c.key.clone());
        let iem = s.who.feed.is_some();
        // Recipients: (session, channel shown).
        let mut to: Vec<(Sid, u32)> = Vec::new();
        match &target {
            Target::Channel(_) | Target::Driver(..) | Target::All => {
                let me = &st.sessions[&id];
                let mut chans = Self::talk_channels(me, &target);
                // (An all-call: only the channels it reaches, not one joined since.)
                if target == Target::All
                    && let Some(t) = me.talk.as_ref()
                {
                    chans.retain(|c| t.reach.contains(c));
                }
                for (rid, r) in &st.sessions {
                    // (The channel's own switch: a talk isn't in one with its voice off.)
                    if *rid == id || !r.features.voice {
                        continue;
                    }
                    // (Who hears it there: [`line::hears`]. Each session comes once: one
                    // copy, shown in the first of its channels the talk is in.)
                    if let Some(c) = r.channels.keys().find(|c| {
                        chans.contains(c) && line::hears(st, &r.who, **c, conversation.as_deref())
                    }) {
                        to.push((*rid, *c));
                    }
                }
            }
            Target::User(name) => {
                for (rid, r) in &st.sessions {
                    if *rid != id && r.features.voice && r.who.answers_to(name) {
                        to.push((*rid, 0));
                    }
                }
            }
            Target::Call(cid) => {
                if let Some(c) = st.calls.get(cid) {
                    let other = if c.a == id { c.b } else { Some(c.a) };
                    if let Some(o) = other {
                        to.push((o, 0));
                    }
                }
            }
        }
        let kind = if iem { 3 } else { 1 };
        let mut dropped = 0u64;
        let sound = Sound {
            kind,
            talker: id,
            seq,
            body,
            private: conversation.is_some(),
        };
        let mut direct = Vec::new();
        for (rid, channel) in to {
            // A session on the link that takes datagrams, a `datagram` talk's: sent
            // at once as one, never queued or sent again (§V.14).
            if datagrams
                && let Some(r) = st.sessions.get(&rid)
                && r.away.is_none()
                && let Some(link) = &r.datagram
            {
                direct.push((link.clone(), rid, channel));
                continue;
            }
            dropped += queue_sound(st, rid, channel, &sound);
        }
        st.frames_dropped += dropped;
        drop(guard);
        if direct.is_empty() {
            return;
        }
        // The datagrams with the lock let go: each takes its connection's own lock, and with
        // many listeners everybody's sound waited behind them. (A talker's packets come here
        // one after another, so theirs stay in order.) One the path can't carry (too large)
        // goes on its stream; one on a connection gone is lost, counted.
        let (mut lost, mut refused) = (Vec::new(), Vec::new());
        for (link, rid, channel) in direct {
            let b = frame(kind, id, channel, seq, data);
            match link.send_datagram(bytes::Bytes::from(b)) {
                Ok(()) => {}
                Err(quinn::SendDatagramError::ConnectionLost(_)) => lost.push(rid),
                Err(_) => refused.push((link.stable_id(), rid, channel)),
            }
        }
        if lost.is_empty() && refused.is_empty() {
            return;
        }
        let mut st = self.st.lock_ok();
        let mut dropped = lost.len() as u64;
        for rid in lost {
            if let Some(r) = st.sessions.get(&rid) {
                r.frames
                    .dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        for (at, rid, channel) in refused {
            // (Still on that connection: not one that came back meanwhile, as someone else.)
            let same = |s: &Session| s.datagram.as_ref().is_some_and(|l| l.stable_id() == at);
            if st.sessions.get(&rid).is_some_and(same) {
                dropped += queue_sound(&mut st, rid, channel, &sound);
            }
        }
        st.frames_dropped += dropped;
    }
}

/// A talker's packet, for its listeners' queues.
struct Sound {
    kind: u8,
    talker: Sid,
    seq: u32,
    body: Arc<[u8]>,
    private: bool,
}

/// Kept beyond the store-and-forward window: the time a handset's reconnect takes after
/// the outage itself.
const FORWARD_MARGIN: Duration = Duration::from_secs(5);

/// Puts a packet into listener `rid`'s queue, shown in `channel`; gives how many the queue
/// dropped for it.
fn queue_sound(st: &mut State, rid: Sid, channel: u32, sound: &Sound) -> u64 {
    let (sf_on, live_keep) = (st.settings.store_forward, st.settings.ws_queue_s);
    let window = st
        .channels
        .get(&channel)
        .and_then(|c| c.store_forward_s)
        .unwrap_or(st.settings.store_forward_s);
    let Some(r) = st.sessions.get_mut(&rid) else {
        return 0;
    };
    // Kept for its window: a live link's slow-link queue; a handset's the longer
    // of that and the channel's store-and-forward, and kept after it is sent too
    // (a link that died without a word swallowed it; a resume sends it again);
    // a handset's link that is down, store-and-forward alone (none: not kept,
    // `missed` has it).
    let forward = sf_on && window > 0 && r.who.handset.is_some();
    let (keep, retain) = if r.away.is_some() {
        if !forward {
            return 0;
        }
        (window, true)
    } else if forward {
        (window.max(live_keep), true)
    } else {
        (live_keep, false)
    };
    r.frames.push(frames::Queued {
        kind: sound.kind,
        talker: sound.talker,
        channel,
        seq: sound.seq,
        body: sound.body.clone(),
        at: Instant::now(),
        // (Store-and-forward a margin longer than its window: an outage as long as the
        // window is over only once the handset is back, some seconds after it.)
        keep: Duration::from_secs(keep as u64)
            + if retain {
                FORWARD_MARGIN
            } else {
                Duration::ZERO
            },
        retain,
        sent: false,
        private: sound.private,
    })
}

/// The entry of a talk's recording whose file holds `w`: none for a file with nothing in
/// it. One cut short ends where its sound does. Its number is its file's (another than the
/// talk began with, where a file of that one was there).
pub(super) fn kept(t: Transmission, w: record::Written) -> Option<Transmission> {
    let end_ms = if w.cut_short {
        t.end_ms.min(t.start_ms + i64::from(w.end_ms))
    } else {
        t.end_ms
    };
    (w.frames > 0).then_some(Transmission {
        id: w.id,
        frames: w.frames,
        end_ms,
        cut_short: w.cut_short,
        ..t
    })
}

/// Whether session `holder`'s talk isn't cut off by a dispatcher's: it has the dispatch
/// permission itself, and the site's `dispatch_waits_for_dispatch` is on.
fn kept_by_dispatch(st: &State, holder: Sid) -> bool {
    st.settings.dispatch_waits_for_dispatch
        && st
            .sessions
            .get(&holder)
            .is_some_and(|h| is_dispatch(&h.who, &st.settings))
}

/// A talk's latency mode (§V.8): its channel's (its own, else the site's); the site's for
/// an all-call, a call or a talk to a person. It sets the frame length the talker codes
/// in (at the talk's start) and whether its sound goes as datagrams (as it is now).
fn talk_latency(settings: &Settings, channels: &BTreeMap<u32, Channel>, t: &Target) -> Latency {
    match t.channel() {
        Some(c) => channels
            .get(&c)
            .map_or(settings.latency, |c| settings.latency_of(c)),
        None => settings.latency,
    }
}

/// The most packets a gap in a client's datagrams skips in the outgoing numbers: a longer
/// one (a long dead zone) is no different to a listener's jitter buffer.
const MAX_SEQ_GAP: u32 = 50;

fn target_json(st: &State, t: &Target) -> Value {
    match t {
        Target::Channel(c) => {
            json!({"channel": st.channels.get(c).map(|c| c.name.clone()), "channel_id": c})
        }
        Target::Driver(c, key) => {
            json!({"channel": st.channels.get(c).map(|c| c.name.clone()), "channel_id": c, "user": key})
        }
        Target::All => json!({"all": true}),
        Target::User(n) => json!({"user": n}),
        Target::Call(c) => json!({"call": c}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A talker's bytes: a burst goes, then no more than so many a second.
    #[test]
    fn a_talkers_bytes_are_limited() {
        let mut r = ByteRate::default();
        let taken = (0..500)
            .filter(|_| r.allow(4000, SOUND_BYTES_PER_S))
            .count();
        assert!((32..40).contains(&taken), "{taken}");
        // As speech goes, at the highest rate and four times as fast: all of it.
        let mut r = ByteRate::default();
        assert!((0..400).all(|_| r.allow(160, SOUND_BYTES_PER_S)));
        // A second on, a second's worth again.
        r.held = SOUND_BYTES_PER_S * SOUND_BURST_S;
        r.at = Instant::now().checked_sub(Duration::from_secs(1));
        assert!(r.allow(4000, SOUND_BYTES_PER_S));
    }

    /// A recording cut short is listed as such, as long as what its file holds; a whole
    /// one as long as the talk; one whose file holds nothing isn't listed.
    #[test]
    fn a_recording_cut_short_is_listed_as_long_as_its_sound() {
        let talk = || Transmission {
            id: 1,
            start_ms: 10_000,
            end_ms: 70_000,
            ..Transmission::default()
        };
        let file = |frames, cut_short| record::Written {
            id: 2,
            frames,
            end_ms: 4000,
            cut_short,
        };
        let t = kept(talk(), file(200, true)).unwrap();
        assert_eq!(t.id, 2, "its file's number");
        assert_eq!((t.frames, t.end_ms, t.cut_short), (200, 14_000, true));
        assert_eq!(serde_json::to_value(&t).unwrap()["cut_short"], true);
        let t = kept(talk(), file(3000, false)).unwrap();
        assert_eq!((t.frames, t.end_ms, t.cut_short), (3000, 70_000, false));
        assert!(kept(talk(), file(0, true)).is_none());
    }
}
