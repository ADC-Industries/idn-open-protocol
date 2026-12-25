//! Messages and the record: text messages, their history, missed transmissions and replays.

use super::*;
use crate::model::{Feature, MAX_MESSAGE_CHARS};

/// Where a channel's messages are published on the site's broker (§V.10): the channel's
/// name as one topic level, never the name as written.
fn messages_topic(channel: &str) -> String {
    format!("messages/{}", idn_mqtt::topic::level(channel))
}

/// A session's end of its connection, taken while the hub's lock is held so the message
/// itself can be handed over once it is let go.
type Listener = tokio::sync::mpsc::UnboundedSender<Out>;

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
        .map(|s| s.tx.clone())
        .collect()
}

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
        // (Asked before the hub's lock: the site's users are the host's.)
        if let Target::User(name) = to
            && !self.person_known(name)
        {
            return Err(Code::NotFound.why("no such person"));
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
        for r in &listeners {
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
        Ok(self.store.history_where(&conv, 100, |m| {
            let of = m.conversation.as_deref();
            line::told(&settings, &who, channel, of) && (driver.is_none() || of == driver)
        })?)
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
        self.store
            .transmissions_since(since_ms, 200, |t| {
                t.from_key() != own
                    && (t.channel.is_some_and(|c| {
                        chans.contains(&c)
                            && line::told(&settings, &who, c, t.conversation.as_deref())
                    }) || t.to.iter().any(|x| who.answers_to(x)))
            })
            .unwrap_or_default()
            .into_iter()
            .map(Transmission::for_members)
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
        self.host
            .audit(&name, "voice.replay", json!({"id": tid, "from": t.from}));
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
