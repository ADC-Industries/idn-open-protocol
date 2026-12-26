//! Messages and the record: text messages, their history, missed transmissions and replays.

use super::*;
use crate::model::{Feature, MAX_MESSAGE_CHARS};

/// Where a channel's messages are published on the site's broker (§V.10): the channel's
/// name as one topic level, never the name as written.
fn messages_topic(channel: &str) -> String {
    format!("messages/{}", idn_mqtt::topic::level(channel))
}

/// A session's end of its connection, taken while the hub's lock is held so the message
/// itself can be handed over once it is let go; and whether it is told who others are for
/// good ([`Hub::sees_keys`]).
type Listener = (out::OutTx, bool);

/// Where a recording's sound is read from ([`Hub::sound_of`]).
pub(crate) enum Sound {
    /// Its file on disk.
    Disk(crate::record::Frames),
    /// Its object, where it was put.
    Bucket(crate::store::ClipAt),
}

/// The connections of the sessions `want` picks out, in the order the hub holds them.
fn connections(st: &State, want: impl Fn(&Session) -> bool) -> Vec<Listener> {
    st.sessions
        .values()
        .filter(|s| want(s))
        .map(|s| (s.tx.clone(), Hub::sees_keys(&s.who)))
        .collect()
}

/// The newest recordings a session's missed talks are looked for among: with few for it, a
/// long time back read every recording's entry.
const MISSED_LOOK_AT: usize = 20_000;

/// A message's text (trimmed) checked: 1 to [`MAX_MESSAGE_CHARS`] characters.
fn message_ok(text: &str) -> Result<(), Refusal> {
    if text.is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(Code::BadRequest.why(format!("a message: 1 to {MAX_MESSAGE_CHARS} characters")));
    }
    Ok(())
}

impl Hub {
    // ---- messages

    /// Whether `key` is someone a direct message may go to: a site user by name, a
    /// handset by its key (`handset:ID` of a handset kept, `driver:ID` of a driver
    /// assigned to one), or a person of the site's program (`person:ID`). Any text was taken, and became a key in the store of its own
    /// (up to a frame's 64 KiB), kept until the retention removed it.
    fn person_known(&self, key: &str) -> bool {
        if !crate::model::valid_name(key) {
            return false;
        }
        if is_person_key(key) {
            return self.person_known_now(key);
        }
        if is_handset_key(key) {
            let hs = self.hs.lock_ok();
            return match key.split_once(':') {
                Some(("handset", id)) => hs.contains_key(id),
                Some(("driver", id)) => hs
                    .values()
                    .any(|h| h.driver.as_ref().is_some_and(|d| d.id == id)),
                _ => false,
            };
        }
        self.host.users().iter().any(|u| u.name == key)
    }

    /// A text from session `id`. Refused (`turned_off`) where messaging is off for the
    /// sender or the channel; someone it is off for is not told of it, and has it in the
    /// history once theirs is on again.
    pub fn message(&self, id: Sid, to: &Target, text: &str) -> Result<(), Refusal> {
        let text = text.trim();
        message_ok(text)?;
        if let Target::User(name) = to {
            // A guest is refused, and counted, before the name is looked up. (The answer
            // said which names the site has, however many were tried.)
            {
                let mut st = self.st.lock_ok();
                let me = st.sessions.get_mut(&id).ok_or_else(gone)?;
                if !me.who.user {
                    if !me.sent.allow(Some(MESSAGES_PER_MINUTE)) {
                        return Err(Code::TooMany.why("too many messages: wait a minute"));
                    }
                    return Err(Code::NotAllowed.why("guests can't message a person"));
                }
            }
            // (Asked before the hub's lock: the site's users are the host's.)
            if !self.person_known(name) {
                return Err(Code::NotFound.why("no such person"));
            }
        }
        let mut st = self.st.lock_ok();
        {
            let who = &st.sessions.get(&id).ok_or_else(gone)?.who;
            Self::need(&st, who, to.channel(), Feature::Messaging)?;
            let Some(me) = st.sessions.get_mut(&id) else {
                return Err(gone());
            };
            let limit = me.who.feed.is_none().then_some(MESSAGES_PER_MINUTE);
            if !me.sent.allow(limit) {
                return Err(Code::TooMany.why("too many messages: wait a minute"));
            }
        }
        let st = st;
        let Some(me) = st.sessions.get(&id) else {
            return Err(gone());
        };
        let from = me.who.name.clone();
        let key = me.who.key().to_owned();
        let ident = me.who.ident.clone();
        let handset = me.who.handset.as_ref().map(|h| h.name.clone());
        let handset_id = me.who.handset.as_ref().map(|h| h.id.clone());
        // In a dispatch line: whose conversation it is (none: an announcement).
        let mut conversation = None;
        let conv = match to {
            Target::Channel(c) | Target::Driver(c, _) => {
                if !me.channels.contains_key(c) {
                    return Err(Code::NotAllowed.why("not in that channel"));
                }
                let driver = match to {
                    Target::Driver(_, key) => Some(key.as_str()),
                    _ => None,
                };
                conversation = line::conversation(&st, &me.who, *c, driver)?;
                store::in_channel(*c)
            }
            Target::User(name) => {
                if !me.who.user {
                    return Err(Code::NotAllowed.why("guests can't message a person"));
                }
                // (A site user named like a handset's or a person's key: those are the
                // other's messages, never theirs.)
                if !me.who.answers_to(&key) {
                    return Err(Code::NotAllowed.why("your name is a handset's or a person's key"));
                }
                // Between two keys: a driver named as a site user never reads theirs.
                store::direct(&key, name)
            }
            _ => return Err(Code::BadRequest.why("a channel or a person")),
        };
        // The hub's lock goes before the store and the broker are touched (a bug run,
        // 3-7): a slow store holds up only this caller, never the rest of Voice.
        drop(st);
        let by = store::Sender {
            from: &from,
            from_id: ident.as_deref(),
            handset: handset.as_deref(),
            handset_id: handset_id.as_deref(),
            conversation: conversation.as_ref(),
        };
        self.deliver(&conv, &by, text, |st| match to {
            Target::Channel(c) | Target::Driver(c, _) => {
                let key = conversation.as_ref().map(|x| x.key.as_str());
                let hears = connections(st, |s| {
                    s.channels.contains_key(c)
                        && line::told(&st.settings, &s.who, *c, key)
                        && Self::on(st, &s.who, Some(*c), Feature::Messaging)
                });
                (Some(*c), hears)
            }
            Target::User(name) => {
                let hears = connections(st, |s| {
                    (s.who.answers_to(name) || s.who.answers_to(&key)) && s.features.messaging
                });
                (None, hears)
            }
            _ => (None, Vec::new()),
        })?;
        Ok(())
    }

    /// A message kept, sent to who hears it and published where it is a channel's, all in
    /// the order of the messages' numbers. `hears`: the channel it is in (none: not on the
    /// broker) and the connections it goes to. Never under the hub's lock.
    fn deliver(
        &self,
        conv: &str,
        by: &store::Sender<'_>,
        text: &str,
        hears: impl FnOnce(&State) -> (Option<u32>, Vec<Listener>),
    ) -> Result<store::Message, Refusal> {
        let order = self.messages.lock_ok();
        let m = self.store.add_message_by(conv, by, text, now_ms())?;
        // Who hears it, read after the write: a session that joined while the store
        // worked still gets the message live rather than only in its history.
        let (topic, listeners) = {
            let st = self.st.lock_ok();
            let (channel, listeners) = hears(&st);
            let topic = channel
                .and_then(|c| st.channels.get(&c))
                .map(|ch| messages_topic(&ch.name));
            (topic, listeners)
        };
        let v = json!({"t": "message", "message": m});
        let for_guests = json!({"t": "message", "message": m.clone().for_guests()});
        for (r, sees_keys) in &listeners {
            let v = if *sees_keys { &v } else { &for_guests };
            let _ = r.send(Out::Json(v.clone()));
        }
        if let Some(topic) = topic {
            self.host.publish(&topic, &json!(m), false);
        }
        drop(order);
        Ok(m)
    }

    /// A program's message (a dispatch system's HTTP API, cues): into a channel, as
    /// `from`; into a dispatch line to all its members, an announcement. Refused
    /// (`turned_off`) while messaging is off for the site or the channel.
    pub fn post(&self, channel: u32, from: &str, text: &str) -> Result<store::Message, Refusal> {
        let text = text.trim();
        message_ok(text)?;
        {
            let st = self.st.lock_ok();
            if !st.channels.contains_key(&channel) {
                return Err(Code::NotFound.why("no such channel"));
            }
            // (The program is nobody with switches of their own.)
            Self::need(&st, &Who::default(), Some(channel), Feature::Messaging)?;
        }
        let by = store::Sender {
            from,
            ..Default::default()
        };
        self.deliver(&store::in_channel(channel), &by, text, |st| {
            let hears = connections(st, |s| {
                s.channels.contains_key(&channel)
                    && Self::on(st, &s.who, Some(channel), Feature::Messaging)
            });
            (Some(channel), hears)
        })
    }

    /// Whether session `id` may have one more thing read for it now (a history, the missed
    /// talks, the site's users), counted: [`LOOKUPS_PER_MINUTE`], a guest
    /// [`GUEST_LOOKUPS_PER_MINUTE`]. (No such session: what it asked says so.)
    pub(crate) fn may_look_up(&self, id: Sid) -> Result<(), Refusal> {
        let mut st = self.st.lock_ok();
        let Some(s) = st.sessions.get_mut(&id) else {
            return Ok(());
        };
        let limit = match s.who.user || s.who.feed.is_some() {
            true => LOOKUPS_PER_MINUTE,
            false => GUEST_LOOKUPS_PER_MINUTE,
        };
        if s.lookups.allow(Some(limit)) {
            Ok(())
        } else {
            Err(Code::TooMany.why("too many requests: wait a minute"))
        }
    }

    /// The newest messages of `to`, as `id` may read them. Refused (`turned_off`) where
    /// messaging is off for it: they are kept, and there once it is on again.
    pub fn history(&self, id: Sid, to: &Target) -> Result<Vec<store::Message>, Refusal> {
        let st = self.st.lock_ok();
        let Some(me) = st.sessions.get(&id) else {
            return Err(gone());
        };
        Self::need(&st, &me.who, to.channel(), Feature::Messaging)?;
        let (conv, channel, driver) = match to {
            Target::Channel(c) if me.channels.contains_key(c) => (store::in_channel(*c), *c, None),
            // One conversation of a dispatch line (the driver may have left it since).
            Target::Driver(c, key) if me.channels.contains_key(c) => {
                if !line::is_line(&st, *c) || !is_dispatch(&me.who, &st.settings) {
                    return Err(Code::NotAllowed
                        .why("one driver's history in a dispatch line is for dispatch"));
                }
                (store::in_channel(*c), *c, Some(key.as_str()))
            }
            // (Not a site user named like a handset's or a person's key.)
            Target::User(n) if me.who.answers_to(me.who.key()) => {
                let conv = store::direct(me.who.key(), n);
                drop(st);
                return Ok(self.store.history(&conv, 100)?);
            }
            _ => return Err(Code::NotAllowed.why("not yours")),
        };
        let (who, settings) = (me.who.clone(), st.settings.clone());
        drop(st);
        // (The newest 100: 500 long ones made a reply of megabytes, and a client asking
        // again and again without reading held them all.)
        let mut found = self.store.history_where(&conv, 100, |m| {
            let of = m.conversation.as_deref();
            line::told(&settings, &who, channel, of) && (driver.is_none() || of == driver)
        })?;
        if !Self::sees_keys(&who) {
            found = found.into_iter().map(store::Message::for_guests).collect();
        }
        Ok(found)
    }

    // ---- recordings

    /// Whether `id` may hear transmission `t`: its channel's member (in a talkback
    /// channel only one who hears it live: its program listener; in a dispatch line only
    /// who hears that conversation), or one it went to or
    /// came from; administrators any.
    pub fn may_hear(&self, id: Sid, t: &Transmission) -> bool {
        let st = self.st.lock_ok();
        st.sessions
            .get(&id)
            .is_some_and(|s| Self::may_hear_now(&st, s, t))
    }

    /// [`Self::may_hear`] for session `s`, as it is now.
    fn may_hear_now(st: &State, s: &Session, t: &Transmission) -> bool {
        s.who.admin
            || t.channel.is_some_and(|c| {
                s.channels.contains_key(&c) && line::hears(st, &s.who, c, t.conversation.as_deref())
            })
            || s.who.answers_to(t.from_key())
            || t.to.iter().any(|x| s.who.answers_to(x))
    }

    /// Transmissions since `since_ms` that `id` may hear, not its own (in a talkback
    /// channel, those it hears live only: members don't hear each other, §V.4; in a
    /// dispatch line, those of the conversations it hears), as members are given them
    /// ([`Transmission::for_members`]). None where voice is off for it.
    pub fn missed(&self, id: Sid, since_ms: i64) -> Vec<Transmission> {
        let (chans, who, settings) = {
            let st = self.st.lock_ok();
            let Some(s) = st.sessions.get(&id) else {
                return Vec::new();
            };
            if !s.features.voice {
                return Vec::new();
            }
            (
                s.channels
                    .keys()
                    .copied()
                    .filter(|c| line::hears(&st, &s.who, *c, None))
                    .filter(|c| Self::on(&st, &s.who, Some(*c), Feature::Voice))
                    .collect::<BTreeSet<u32>>(),
                s.who.clone(),
                st.settings.clone(),
            )
        };
        // (Its own by the key alone: a guest's too, who answers to none.)
        let own = who.key();
        // Nothing can be for it: nothing is read. (Each request read every recording's
        // entry to find none.)
        if chans.is_empty() && !who.answers_to(own) {
            return Vec::new();
        }
        let pick = store::Pick {
            since_ms,
            limit: 200,
            look_at: MISSED_LOOK_AT,
            ..Default::default()
        };
        self.store
            .transmissions(&pick, |t| {
                t.from_key() != own
                    && (t.channel.is_some_and(|c| {
                        chans.contains(&c)
                            && line::told(&settings, &who, c, t.conversation.as_deref())
                    }) || t.to.iter().any(|x| who.answers_to(x)))
            })
            .unwrap_or_default()
            .into_iter()
            .map(|t| match Self::sees_keys(&who) {
                true => t.for_members(),
                false => t.for_guests(),
            })
            .collect()
    }

    /// Where recording `t`'s sound is read from: its file while it is on disk, else its
    /// object where that was put, whatever the setting says now; `NotFound` when it is in neither. With the file gone
    /// and no object in `t`, its entry is read again: it may have been sent to the bucket
    /// since `t` was read. On a thread that may wait.
    pub(crate) fn sound_of(&self, t: &Transmission) -> std::io::Result<Sound> {
        match crate::record::Frames::open(&self.dir, t.id) {
            Ok(f) => Ok(Sound::Disk(f)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let at = match t.clip() {
                    Some(at) => Some(at),
                    None => self.store.transmission(t.id)?.and_then(|t| t.clip()),
                };
                at.map(Sound::Bucket).ok_or(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Sends a recording to `id` as replay frames, paced in real time, on a thread. Read
    /// here, so called where waiting is allowed (never on a runtime's worker): a recording
    /// sent to the site's bucket is read from there. It stops, with its `replay_end`, once
    /// the session is another person or may no longer hear the recording, or ends; one
    /// whose connection is lost is told at its resume. Refused (`turned_off`), or stopped,
    /// where voice is off for it or for the recording's channel.
    pub fn replay(self: &Arc<Self>, id: Sid, tid: u64) -> Result<(), Refusal> {
        let t = self
            .store
            .transmission(tid)?
            .ok_or_else(|| Code::NotFound.why("no such recording"))?;
        // (Who asked, taken with the check: the session may be another person's by the time
        // the sound is read.)
        let (n, key, name) = {
            let mut st = self.st.lock_ok();
            let asked = st
                .sessions
                .get(&id)
                .filter(|s| Self::may_hear_now(&st, s, &t))
                .map(|s| (s.who.key().to_owned(), s.who.name.clone()));
            let Some((key, name)) = asked else {
                return Err(Code::NotAllowed.why("not yours to hear"));
            };
            Self::need(&st, &st.sessions[&id].who, t.channel, Feature::Voice)?;
            if st.replaying.contains_key(&id) {
                return Err(Code::Busy.why("a recording is playing already"));
            }
            // (Each reads a recording whole.)
            if let Some(s) = st.sessions.get_mut(&id)
                && !s.replays.allow(Some(REPLAYS_PER_MINUTE))
            {
                return Err(Code::TooMany.why("too many replays: wait a minute"));
            }
            let n = st.next_replay;
            st.next_replay += 1;
            st.replaying.insert(id, Replay { n, tid });
            (n, key, name)
        };
        // On disk, else (sent there) from the site's bucket.
        let frames = match self.sound_of(&t) {
            Ok(Sound::Disk(f)) => f.collect::<std::io::Result<Vec<_>>>(),
            Ok(Sound::Bucket(at)) => self.bucket_frames(t.id, &at),
            Err(e) => Err(e),
        };
        let frames = match frames {
            Ok(f) => f,
            Err(e) => {
                // (The error says it is over, unless its `replay_end` did meanwhile.)
                let mut st = self.st.lock_ok();
                if Self::replays(&st, id, n) {
                    st.replaying.remove(&id);
                }
                return Err(e.into());
            }
        };
        // (Ended meanwhile: the session gone, or on another connection.)
        if !Self::replays(&self.st.lock_ok(), id, n) {
            return Err(gone());
        }
        if self.replay_audit_due(id, tid) {
            self.host
                .audit(&name, "voice.replay", json!({"id": tid, "from": t.from}));
        }
        let channel = t.channel.unwrap_or(0);
        let me = self.clone();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            for (k, (ms, data)) in frames.iter().enumerate() {
                tokio::time::sleep_until(start + Duration::from_millis(*ms as u64)).await;
                // Asked again for each frame, and the frame queued under the same lock:
                // none comes after the `hello` of another person, nor after what the
                // session may hear changed (a permission, a channel left).
                let st = me.st.lock_ok();
                if !Self::replays(&st, id, n) {
                    // (Ended, and told: the session gone, or on another connection.)
                    return;
                }
                let Some(s) = st.sessions.get(&id) else {
                    return;
                };
                if s.who.key() != key
                    || !Self::may_hear_now(&st, s, &t)
                    || !Self::on(&st, &s.who, t.channel, Feature::Voice)
                {
                    break;
                }
                let f = frame(2, 0, channel, k as u32, data);
                if s.tx.send(Out::Frame(f)).is_err() {
                    // (Its connection is lost: told at its resume, or gone with it.)
                    return;
                }
            }
            let mut st = me.st.lock_ok();
            let lost = st.sessions.get(&id).is_none_or(|s| s.tx.is_closed());
            if Self::replays(&st, id, n) && !lost {
                Self::end_replay_locked(&mut st, id);
            }
        });
        Ok(())
    }

    /// Whether session `id`'s replay of recording `tid` goes into the audit: once a minute
    /// does. (A short one in a loop pushed others' lines out of it.)
    fn replay_audit_due(&self, id: Sid, tid: u64) -> bool {
        let mut st = self.st.lock_ok();
        let Some(s) = st.sessions.get_mut(&id) else {
            return true;
        };
        s.replays_audited
            .retain(|_, at| at.elapsed() < Duration::from_secs(60));
        if s.replays_audited.contains_key(&tid) {
            return false;
        }
        s.replays_audited.insert(tid, Instant::now());
        true
    }

    /// Whether session `id`'s replay is still the one numbered `n`.
    fn replays(st: &State, id: Sid, n: u64) -> bool {
        st.replaying.get(&id).is_some_and(|r| r.n == n)
    }

    /// Session `id`'s replay, if it has one, is over: it is told (`replay_end`), where it is
    /// connected now, and no frame comes after. The one place a replay's end is told.
    /// (A replay whose session ended, or moved to another connection, stopped without it.)
    pub(super) fn end_replay_locked(st: &mut State, id: Sid) {
        if let Some(r) = st.replaying.remove(&id)
            && let Some(s) = st.sessions.get(&id)
        {
            send(s, json!({"t": "replay_end", "id": r.tid}));
        }
    }

    /// [`Self::end_replay_locked`] for a session whose connection, numbered `conn`, is
    /// about to be closed.
    pub(crate) fn end_replay(&self, id: Sid, conn: u64) {
        let mut st = self.st.lock_ok();
        if st.sessions.get(&id).is_some_and(|s| s.conn == conn) {
            Self::end_replay_locked(&mut st, id);
        }
    }
}

#[cfg(test)]
mod topic_tests {
    use super::messages_topic;

    /// The channel's name is written as one level, never as it stands.
    #[test]
    fn a_channels_messages_go_to_its_level() {
        assert_eq!(messages_topic("Crew"), "messages/Crew");
        assert_eq!(messages_topic("Gate 2"), "messages/Gate 2");
        assert_eq!(messages_topic("a/b"), "messages/a%2Fb");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};
    use tokio::sync::mpsc::UnboundedReceiver;

    /// A site with bob and sam, which keeps its audit.
    #[derive(Default)]
    struct Site(Mutex<Vec<String>>);

    impl Host for Site {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            ["bob", "sam"]
                .map(|n| User::with_role(n, "operator", false))
                .into()
        }
        fn audit(&self, _: &str, what: &str, _: Value) {
            self.0.lock_ok().push(what.to_owned());
        }
    }

    struct Rig {
        h: Arc<Hub>,
        site: Arc<Site>,
        hall: u32,
        _dir: idn_common::testing::TempDir,
    }

    impl Rig {
        fn new(name: &str) -> Rig {
            let dir = idn_common::testing::TempDir::new(name);
            let store = Store::open(dir.path(), None).unwrap();
            let site = Arc::new(Site::default());
            let h = Hub::new(store, dir.path().to_path_buf(), site.clone(), None).unwrap();
            let hall = serde_json::from_value(json!({
                "id": 0, "name": "Hall", "kind": "walkie", "access": "guest",
            }))
            .unwrap();
            let hall = h.put_channel(hall).unwrap().id;
            Rig {
                h,
                site,
                hall,
                _dir: dir,
            }
        }

        fn connect(&self, who: Who) -> (Sid, UnboundedReceiver<Out>) {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (self.h.connect(who, tx).unwrap().0, rx)
        }

        fn user(&self, name: &str) -> (Sid, UnboundedReceiver<Out>) {
            let who = crate::http::who_of(&User::with_role(name, "operator", false));
            self.connect(who)
        }

        /// A recording `t` of two packets.
        fn recorded(&self, t: Transmission) -> u64 {
            let id = self.h.store.next_transmission().unwrap();
            let t = Transmission { id, ..t };
            let mut r = self.h.recorder.begin(std::slice::from_ref(&t)).unwrap();
            for _ in 0..2 {
                r.frame(&Arc::from(&[0xF8u8, 1][..]));
            }
            let w = r.finish().pop().unwrap().wait();
            let t = Transmission {
                frames: w.frames,
                ..t
            };
            self.h.store.put_transmission(&t).unwrap();
            id
        }
    }

    /// The messages told since the last look.
    fn messages(rx: &mut UnboundedReceiver<Out>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            if let Out::Json(mut v) = o
                && v["t"] == "message"
            {
                out.push(v["message"].take());
            }
        }
        out
    }

    /// A guest's message to a person is refused alike for a name the site has and one it
    /// hasn't, and counted.
    #[test]
    fn a_guest_learns_no_account_name() {
        let r = Rig::new("voice-guest-names");
        let (guest, _rx) = r.connect(Who::default());
        let to = |n: &str| {
            let to = Target::User(n.into());
            r.h.message(guest, &to, "hello").unwrap_err()
        };
        let (known, unknown) = (to("bob"), to("nobody"));
        assert_eq!((known.code, &known.text), (unknown.code, &unknown.text));
        assert_eq!(known.code, Code::NotAllowed);
        for _ in 2..MESSAGES_PER_MINUTE {
            to("nobody");
        }
        assert_eq!(to("bob").code, Code::TooMany);
        assert_eq!(to("nobody").code, Code::TooMany);
        // A person is told, and messages who is there.
        let (bob, _rx) = r.user("bob");
        let to = |n: &str| r.h.message(bob, &Target::User(n.into()), "hello");
        assert_eq!(to("nobody").unwrap_err().code, Code::NotFound);
        to("sam").unwrap();
    }

    /// Asking again and again is refused past a minute's many, a guest sooner; each session
    /// by itself.
    #[test]
    fn lookups_in_a_loop_are_limited() {
        let r = Rig::new("voice-lookups");
        let (guest, _rx) = r.connect(Who::default());
        let (bob, _rx2) = r.user("bob");
        for (id, most) in [(guest, GUEST_LOOKUPS_PER_MINUTE), (bob, LOOKUPS_PER_MINUTE)] {
            for _ in 0..most {
                r.h.may_look_up(id).unwrap();
            }
            assert_eq!(r.h.may_look_up(id).unwrap_err().code, Code::TooMany);
        }
    }

    /// A short recording replayed in a loop: so many times a minute, and one line of it in
    /// the audit.
    #[tokio::test]
    async fn replays_in_a_loop_do_not_flood_the_audit() {
        let r = Rig::new("voice-replay-loop");
        let (guest, _rx) = r.connect(Who::default());
        r.h.join(guest, r.hall, None).unwrap();
        let talk = r.recorded(Transmission {
            channel: Some(r.hall),
            from: "bob".into(),
            ..Default::default()
        });
        let (mut started, mut refused) = (0, 0);
        for _ in 0..REPLAYS_PER_MINUTE + 10 {
            match r.h.replay(guest, talk) {
                Ok(()) => started += 1,
                Err(e) => {
                    assert_eq!(e.code, Code::TooMany);
                    refused += 1;
                }
            }
            r.h.end_replay(guest, 0);
        }
        assert_eq!((started, refused), (REPLAYS_PER_MINUTE, 10));
        // (The audit is written on a thread of its own: a later line has all before it.)
        r.h.host.audit("test", "last", Value::Null);
        let site = r.site.clone();
        let lines = tokio::task::spawn_blocking(move || {
            idn_common::testing::wait_for("the audit", Duration::from_secs(10), || {
                site.0.lock_ok().iter().any(|l| l == "last")
            });
            site.0.lock_ok().clone()
        });
        let lines = lines.await.unwrap();
        assert_eq!(lines.iter().filter(|l| *l == "voice.replay").count(), 1);
    }

    /// A guest is told who sent a message and who talked by name alone; a signed-in member
    /// by their key too. A guest in no channel missed nothing.
    #[test]
    fn a_guest_is_told_no_keys_in_messages_and_missed_talks() {
        let r = Rig::new("voice-guest-keys");
        let (guest, mut guest_rx) = r.connect(Who::default());
        assert!(r.h.missed(guest, 0).is_empty());
        let (bob, mut bob_rx) = r.user("bob");
        for id in [guest, bob] {
            r.h.join(id, r.hall, None).unwrap();
        }
        let by = store::Sender {
            from: "Dan",
            from_id: Some("driver:D1"),
            handset: Some("Truck 1"),
            handset_id: Some("h1"),
            conversation: None,
        };
        let (h, hall) = (&r.h, r.hall);
        h.deliver(&store::in_channel(hall), &by, "gate 2", |st| {
            let all = connections(st, |s| s.channels.contains_key(&hall));
            (Some(hall), all)
        })
        .unwrap();
        r.recorded(Transmission {
            channel: Some(hall),
            from: "Dan".into(),
            from_id: Some("driver:D1".into()),
            handset: Some("Truck 1".into()),
            handset_id: Some("h1".into()),
            start_ms: 1,
            ..Default::default()
        });
        for (id, rx, sees) in [(guest, &mut guest_rx, false), (bob, &mut bob_rx, true)] {
            let live = messages(rx).pop().unwrap();
            let kept = json!(h.history(id, &Target::Channel(hall)).unwrap()[0]);
            let missed = json!(h.missed(id, 0)[0]);
            for v in [live, kept, missed] {
                assert_eq!(
                    (&v["from"], &v["handset"]),
                    (&json!("Dan"), &json!("Truck 1"))
                );
                assert_eq!(v["from_id"] == "driver:D1", sees, "{v}");
                assert_eq!(v["handset_id"] == "h1", sees, "{v}");
            }
        }
    }

    /// An account removed and another made with its name: the second has nothing of the
    /// first's; the others' and the channel's records stay.
    #[test]
    fn a_new_account_has_nothing_of_the_old_one_of_its_name() {
        let r = Rig::new("voice-former");
        let (bob, _bob_rx) = r.user("bob");
        let (sam, mut sam_rx) = r.user("sam");
        r.h.join(bob, r.hall, None).unwrap();
        r.h.message(bob, &Target::User("sam".into()), "to sam")
            .unwrap();
        r.h.message(sam, &Target::User("bob".into()), "to bob")
            .unwrap();
        r.h.message(bob, &Target::Channel(r.hall), "all").unwrap();
        r.h.set_instant_from(sam, InstantFrom::Never).unwrap();
        let talk = r.recorded(Transmission {
            from: "bob".into(),
            to: vec!["sam".into()],
            start_ms: 1,
            ..Default::default()
        });
        assert_eq!(r.h.missed(sam, 0).len(), 1);
        r.h.forget_user("sam").unwrap();
        assert!(r.h.who(sam).is_none(), "the session ended");
        let mut closed = false;
        while let Ok(o) = sam_rx.try_recv() {
            closed |= matches!(o, Out::Close(_));
        }
        assert!(closed);
        let (sam, _rx) = r.user("sam");
        assert!(r.h.missed(sam, 0).is_empty());
        let with = |id: Sid, n: &str| r.h.history(id, &Target::User(n.into())).unwrap();
        assert!(with(sam, "bob").is_empty() && with(bob, "sam").is_empty());
        let own = r.h.store.try_user_settings("sam").unwrap();
        assert_eq!(own.instant_from, UserSettings::default().instant_from);
        let t = r.h.store.transmission(talk).unwrap().unwrap();
        assert_eq!((t.from.as_str(), t.to), ("bob", vec!["former:sam".into()]));
        assert!(!r.h.may_hear(sam, &r.h.store.transmission(talk).unwrap().unwrap()));
        let hall = r.h.history(bob, &Target::Channel(r.hall)).unwrap();
        assert_eq!(hall.len(), 1);
    }
}
