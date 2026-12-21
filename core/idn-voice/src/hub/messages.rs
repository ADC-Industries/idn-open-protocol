//! Messages and the record: text messages, their history, missed transmissions and replays.

use super::*;
use crate::model::MAX_MESSAGE_CHARS;

/// Where a channel's messages are published on the site's broker (§V.10): the channel's
/// name as one topic level, never the name as written.
fn messages_topic(channel: &str) -> String {
    format!("messages/{}", idn_mqtt::topic::level(channel))
}

/// A session's end of its connection, taken while the hub's lock is held so the message
/// itself can be handed over once it is let go.
type Listener = tokio::sync::mpsc::UnboundedSender<Out>;

/// The connections of the sessions `want` picks out, in the order the hub holds them.
fn connections(st: &State, want: impl Fn(&Session) -> bool) -> Vec<Listener> {
    st.sessions
        .values()
        .filter(|s| want(s))
        .map(|s| s.tx.clone())
        .collect()
}

/// A message's text (trimmed) checked: 1 to [`MAX_MESSAGE_CHARS`] characters.
fn message_ok(text: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().count() > MAX_MESSAGE_CHARS {
        return Err(format!("a message: 1 to {MAX_MESSAGE_CHARS} characters"));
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

    pub fn message(&self, id: Sid, to: &Target, text: &str) -> Result<(), String> {
        let text = text.trim();
        message_ok(text)?;
        // (Asked before the hub's lock: the site's users are the host's.)
        if let Target::User(name) = to
            && !self.person_known(name)
        {
            return Err("no such person".into());
        }
        let mut st = self.st.lock_ok();
        {
            let Some(me) = st.sessions.get_mut(&id) else {
                return Err("gone".into());
            };
            let limit = me.who.feed.is_none().then_some(MESSAGES_PER_MINUTE);
            if !me.sent.allow(limit) {
                return Err("too many messages: wait a minute".into());
            }
        }
        let st = st;
        let Some(me) = st.sessions.get(&id) else {
            return Err("gone".into());
        };
        let from = me.who.name.clone();
        let key = me.who.key().to_owned();
        let ident = me.who.ident.clone();
        let handset = me.who.handset.as_ref().map(|h| h.name.clone());
        let handset_id = me.who.handset.as_ref().map(|h| h.id.clone());
        let conv = match to {
            Target::Channel(c) => {
                if !me.channels.contains_key(c) {
                    return Err("not in that channel".into());
                }
                store::in_channel(*c)
            }
            Target::User(name) => {
                if !me.who.user {
                    return Err("guests can't message a person".into());
                }
                // Between two keys: a driver named as a site user never reads theirs.
                store::direct(&key, name)
            }
            _ => return Err("a channel or a person".into()),
        };
        // The hub's lock goes before the store and the broker are touched (a bug run,
        // 3-7): a slow store holds up only this caller, never the rest of Voice.
        drop(st);
        let order = self.messages.lock_ok();
        let m = self
            .store
            .add_message_by(
                &conv,
                &store::Sender {
                    from: &from,
                    from_id: ident.as_deref(),
                    handset: handset.as_deref(),
                    handset_id: handset_id.as_deref(),
                },
                text,
                now_ms(),
            )
            .map_err(|e| e.to_string())?;
        // Who hears it, read after the write: a session that joined while the store
        // worked still gets the message live rather than only in its history.
        let (topic, listeners) = {
            let st = self.st.lock_ok();
            match to {
                Target::Channel(c) => (
                    st.channels.get(c).map(|ch| messages_topic(&ch.name)),
                    connections(&st, |s| s.channels.contains_key(c)),
                ),
                Target::User(name) => (
                    None,
                    connections(&st, |s| s.who.answers_to(name) || s.who.answers_to(&key)),
                ),
                _ => (None, Vec::new()),
            }
        };
        let v = json!({"t": "message", "message": m});
        for r in &listeners {
            let _ = r.send(Out::Json(v.clone()));
        }
        if let Some(topic) = topic {
            self.host.publish(&topic, &json!(m), false);
        }
        drop(order);
        Ok(())
    }

    /// A program's message (a dispatch system's HTTP API, cues): into a channel, as `from`.
    pub fn post(&self, channel: u32, from: &str, text: &str) -> Result<store::Message, String> {
        let text = text.trim();
        message_ok(text)?;
        {
            let st = self.st.lock_ok();
            if !st.channels.contains_key(&channel) {
                return Err("no such channel".into());
            }
        }
        // As in [`Hub::message`]: nothing of the store or the broker under the hub's lock.
        let order = self.messages.lock_ok();
        let m = self
            .store
            .add_message(&store::in_channel(channel), from, text, now_ms())
            .map_err(|e| e.to_string())?;
        let (topic, listeners) = {
            let st = self.st.lock_ok();
            (
                st.channels.get(&channel).map(|ch| messages_topic(&ch.name)),
                connections(&st, |s| s.channels.contains_key(&channel)),
            )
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

    pub fn history(&self, id: Sid, to: &Target) -> Result<Vec<store::Message>, String> {
        let st = self.st.lock_ok();
        let Some(me) = st.sessions.get(&id) else {
            return Err("gone".into());
        };
        let conv = match to {
            Target::Channel(c) if me.channels.contains_key(c) => store::in_channel(*c),
            Target::User(n) if me.who.user => store::direct(me.who.key(), n),
            _ => return Err("not yours".into()),
        };
        drop(st);
        // (The newest 100: 500 long ones made a reply of megabytes, and a client asking
        // again and again without reading held them all.)
        self.store.history(&conv, 100).map_err(|e| e.to_string())
    }

    // ---- recordings

    /// Whether `id` may hear transmission `t`: its channel's member (in a talkback
    /// channel only one who hears it live: its program listener), or one it went to or
    /// came from; administrators any.
    pub fn may_hear(&self, id: Sid, t: &Transmission) -> bool {
        let st = self.st.lock_ok();
        let Some(s) = st.sessions.get(&id) else {
            return false;
        };
        let key = s.who.key();
        s.who.admin
            || t.channel
                .is_some_and(|c| s.channels.contains_key(&c) && hears(&st.channels, s, c))
            || (s.who.user && (t.from_key() == key || t.to.iter().any(|x| x == key)))
    }

    /// Transmissions since `since_ms` that `id` may hear, not its own (in a talkback
    /// channel, those it hears live only: members don't hear each other, §V.4).
    pub fn missed(&self, id: Sid, since_ms: i64) -> Vec<Transmission> {
        let (chans, name, user) = {
            let st = self.st.lock_ok();
            let Some(s) = st.sessions.get(&id) else {
                return Vec::new();
            };
            (
                s.channels
                    .keys()
                    .copied()
                    .filter(|c| hears(&st.channels, s, *c))
                    .collect::<BTreeSet<u32>>(),
                s.who.key().to_owned(),
                s.who.user,
            )
        };
        self.store
            .transmissions_since(since_ms, 200, |t| {
                t.from_key() != name
                    && (t.channel.is_some_and(|c| chans.contains(&c))
                        || (user && t.to.contains(&name)))
            })
            .unwrap_or_default()
    }

    /// Sends a recording to `id` as replay frames, paced in real time, on a thread. Read
    /// here, so called where waiting is allowed (never on a runtime's worker): a recording
    /// sent to the site's bucket is read from there.
    pub fn replay(self: &Arc<Self>, id: Sid, tid: u64) -> Result<(), String> {
        let t = self
            .store
            .transmission(tid)
            .map_err(|e| e.to_string())?
            .ok_or("no such recording")?;
        if !self.may_hear(id, &t) {
            return Err("not yours to hear".into());
        }
        if !self.st.lock_ok().replaying.insert(id) {
            return Err("a recording is playing already".into());
        }
        // On disk, else (sent there) from the site's bucket.
        let frames = match crate::record::read(&self.dir, tid) {
            Ok(f) => Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match t.object.as_deref() {
                Some(key) => self.bucket_frames(key),
                None => Err(e.to_string()),
            },
            Err(e) => Err(e.to_string()),
        };
        let frames = match frames {
            Ok(f) => f,
            Err(e) => {
                self.st.lock_ok().replaying.remove(&id);
                return Err(e);
            }
        };
        // (Gone meanwhile: its mark taken off too; a session given its number again was
        // refused every replay.)
        let Some(tx) = self.st.lock_ok().sessions.get(&id).map(|s| s.tx.clone()) else {
            self.st.lock_ok().replaying.remove(&id);
            return Err("gone".into());
        };
        if let Some(w) = self.who(id) {
            self.host
                .audit(&w.name, "voice.replay", json!({"id": tid, "from": t.from}));
        }
        let channel = t.channel.unwrap_or(0);
        let me = self.clone();
        tokio::spawn(async move {
            struct Done(Arc<Hub>, Sid);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.st.lock_ok().replaying.remove(&self.1);
                }
            }
            let _done = Done(me, id);
            let start = tokio::time::Instant::now();
            for (k, (ms, data)) in frames.iter().enumerate() {
                tokio::time::sleep_until(start + Duration::from_millis(*ms as u64)).await;
                let f = frame(2, 0, channel, k as u32, data);
                if tx.send(Out::Frame(f)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Out::Json(json!({"t": "replay_end", "id": tid})));
        });
        Ok(())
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
