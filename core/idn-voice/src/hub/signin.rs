//! A handset signing in (§V.13): who its credential makes it; its session kept through a
//! dropped link (its sound queued) and resumed with its token; its sessions ended; its
//! sessions following its record (its driver, its name, its channels).

use super::handsets::{CREDENTIAL_PREFIX, expired, same};
use super::{FrameQueue, HandsetTag, Hub, Out, Sid, State, Who, is_dispatch, may, now_ms, send};
use crate::data::SessionEvent;
use crate::model::{Handset, UserSettings};
use crate::pushes::DataAcks;
use idn_common::sync::LockOk as _;
use idn_open_protocol::hash::sha256_hex;
use idn_open_protocol::random;
use idn_voice_audio::reason;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

/// A session's resume token (§V.13).
pub(crate) fn resume_token() -> String {
    random::token_b32(24)
}

impl Hub {
    /// The handset a credential (`Authorization: Bearer …`) is, if it is a live one's
    /// (not revoked, not past its expiry though the clean-up hasn't revoked it yet).
    pub fn handset_by_credential(&self, token: &str) -> Option<Handset> {
        let rest = token.strip_prefix(CREDENTIAL_PREFIX)?;
        let (id, _) = rest.split_once('.')?;
        let h = self.hs.lock_ok().get(id).cloned()?;
        let ok = !h.revoked
            && !expired(&h, now_ms())
            && !h.secret_sha256.is_empty()
            && same(&h.secret_sha256, &sha256_hex(token.as_bytes()));
        ok.then_some(h)
    }

    /// Who a handset's session is: its driver (their name shown, `driver:<id>` its key,
    /// their roles and assigned channels), else "Handset NAME" (`handset:<id>`) with the
    /// role `handset`. Never an administrator, never a site user's identity.
    pub fn handset_who(&self, h: &Handset) -> Who {
        let tag = HandsetTag {
            id: h.id.clone(),
            name: h.name.clone(),
            driver: h.driver.as_ref().map(|d| d.id.clone()),
            secret: h.secret_sha256.clone(),
        };
        match &h.driver {
            Some(d) => {
                let (granted, listen_only) = self.assigned(&d.channels);
                Who {
                    name: d.name.clone(),
                    ident: Some(format!("driver:{}", d.id)),
                    user: true,
                    roles: d.roles.clone(),
                    handset: Some(tag),
                    granted,
                    listen_only,
                    talk_off: h.talk_off.clone(),
                    talk_default: d.talk_default.clone(),
                    direct: d.direct,
                    ..Default::default()
                }
            }
            None => Who {
                name: format!("Handset {}", h.name),
                ident: Some(format!("handset:{}", h.id)),
                user: true,
                roles: vec!["handset".into()],
                handset: Some(tag),
                talk_off: h.talk_off.clone(),
                ..Default::default()
            },
        }
    }

    fn handset_sessions(st: &State, id: &str) -> Vec<Sid> {
        st.sessions
            .iter()
            .filter(|(_, s)| s.who.handset.as_ref().is_some_and(|h| h.id == id))
            .map(|(k, _)| *k)
            .collect()
    }

    /// Whether handset `id`'s record still has the credential `secret` and isn't revoked
    /// or past its expiry (under `hs`, held by the caller).
    fn handset_live(hs: &BTreeMap<String, Handset>, id: &str, secret: &str) -> bool {
        hs.get(id)
            .is_some_and(|r| !r.revoked && !expired(r, now_ms()) && same(&r.secret_sha256, secret))
    }

    /// Joins `sid` to its assignment's channels it isn't in (a driver's, a person's),
    /// noting them as the assignment's.
    pub(super) fn join_granted(&self, st: &mut State, sid: Sid, granted: &[u32]) {
        for &c in granted {
            let inside = st
                .sessions
                .get(&sid)
                .is_some_and(|s| s.channels.contains_key(&c));
            if !inside
                && self.join_locked(st, sid, c, false).is_ok()
                && let Some(s) = st.sessions.get_mut(&sid)
            {
                s.by_driver.insert(c);
            }
        }
    }

    /// A new resume token for `sid`, sent in its next `hello`: kept with the one it last
    /// proved it has (its last resume's, or its first) and any sent since (§V.13.6).
    fn new_token(st: &mut State, sid: Sid) -> Option<String> {
        let s = st.sessions.get_mut(&sid)?;
        let t = resume_token();
        s.resume.push(t.clone());
        // (The first is the proved one; at most eight in all.)
        while s.resume.len() > 8 {
            s.resume.remove(1);
        }
        Some(t)
    }

    /// A handset's session just connected afresh (its `hello` sent; not a resume): an
    /// earlier session of the same handset — waiting for its resume, or on a link not yet
    /// known lost — is closed and taken over, its channels joined again (`rejoined`), its
    /// driver's channels joined.
    pub fn handset_connected(&self, sid: Sid) {
        let mut st = self.st.lock_ok();
        let Some(who) = st.sessions.get(&sid).map(|s| s.who.clone()) else {
            return;
        };
        let Some(tag) = who.handset.clone() else {
            return;
        };
        let older: Vec<Sid> = Self::handset_sessions(&st, &tag.id)
            .into_iter()
            .filter(|s| *s != sid)
            .collect();
        let mut carry: Vec<(u32, bool, bool)> = Vec::new();
        for &o in &older {
            if let Some(s) = st.sessions.get(&o) {
                // The same person (driver) gets password channels back too, those they
                // entered with the password; one only their assignment put them in is
                // theirs again only while it is still assigned.
                let same_person = s.who.key() == who.key();
                carry.extend(s.channels.keys().map(|c| {
                    let assigned = s.by_driver.contains(c);
                    (*c, same_person && !assigned, assigned && same_person)
                }));
            }
            // (Its talk ends and its floors go now, not when its link times out.)
            self.end_session_locked(&mut st, o, reason::bye::TAKEN_OVER);
        }
        let mut rejoined = Vec::new();
        for (c, same_person, assigned) in carry {
            if self.join_locked(&mut st, sid, c, same_person).is_ok() {
                rejoined.push(c);
                if assigned && let Some(s) = st.sessions.get_mut(&sid) {
                    s.by_driver.insert(c);
                }
            }
        }
        self.join_granted(&mut st, sid, &who.granted);
        if !rejoined.is_empty()
            && let Some(s) = st.sessions.get(&sid)
        {
            send(s, json!({"t": "rejoined", "channels": rejoined}));
        }
        drop(st);
    }

    /// A handset's connection back with a resume token (§V.13.6): its session — identity,
    /// channels, its place in them — on the new connection at once, a fresh `hello`
    /// (`resumed`: true, `backlog`: the sound frames to send, sent next), no re-join.
    /// `have` (the client's last `seq` from each talker): what it didn't get is sent again,
    /// from what the session kept. `None` (a fresh connect then): no such session (its
    /// window over, a wrong token), or a credential no longer the handset's. Its session,
    /// its sound queue and connection number. (`tx`: a plain channel, not bounded in
    /// bytes; a client's connection has its own.)
    pub fn handset_resume(
        &self,
        handset: &HandsetTag,
        token: &str,
        tx: tokio::sync::mpsc::UnboundedSender<Out>,
        have: Option<&HashMap<Sid, u32>>,
    ) -> Option<(Sid, Arc<FrameQueue>, u64)> {
        let acks = DataAcks::default();
        self.handset_resume_on(handset, token, super::out::OutTx::plain(tx), have, &acks)
    }

    /// [`Self::handset_resume`] on a connection's own queue.
    pub(crate) fn handset_resume_on(
        &self,
        handset: &HandsetTag,
        token: &str,
        tx: super::out::OutTx,
        have: Option<&HashMap<Sid, u32>>,
        acks: &DataAcks,
    ) -> Option<(Sid, Arc<FrameQueue>, u64)> {
        let find = |st: &State| {
            st.sessions
                .iter()
                .find(|(_, s)| {
                    s.who.handset.as_ref().is_some_and(|h| h.id == handset.id)
                        && s.resume.iter().any(|t| same(t, token))
                })
                .map(|(k, s)| (*k, s.conn, s.who.clone()))
        };
        // The record and the session checked again under the locks the change is made
        // under: a revoke in between loses whole. Another resume with the same token in
        // between (a client's overlapping tries) doesn't make this one fail: the token
        // still good, it resumes after it as it would a moment later (a lab check: failed,
        // it connected afresh and took the session over, ending the connection the client
        // had kept with "this handset connected again"). Who it is (a driver changed
        // meanwhile) is taken under the lock; its settings read again if that changed.
        let (mut st, sid, who, settings) = 'found: {
            for _ in 0..3 {
                let (sid, _, who) = find(&self.st.lock_ok())?;
                let settings = self.store.user_settings(who.key());
                let hs = self.hs.lock_ok();
                if !Self::handset_live(&hs, &handset.id, &handset.secret) {
                    return None;
                }
                let st = self.st.lock_ok();
                drop(hs);
                match find(&st) {
                    Some((s2, _, w2)) if s2 == sid && w2.key() == who.key() => {
                        break 'found (st, sid, w2, settings);
                    }
                    Some((s2, _, _)) if s2 == sid => continue,
                    _ => return None,
                }
            }
            return None;
        };
        // (A talk on the connection it left ends cleanly: its floor goes.)
        self.stop_talk_locked(&mut st, sid, reason::talk::LINK_LOST);
        let dispatch = is_dispatch(&who, &st.settings);
        let had = st.sessions.get(&sid)?.pushes;
        let pushes = Self::pushes_opened(&mut st, had, sid, &who, acks);
        let s = st.sessions.get_mut(&sid)?;
        if s.away.is_none() {
            // The connection it left isn't known lost yet: told, and let go.
            let _ = s.tx.send(Out::Close(reason::bye::RESUMED_ELSEWHERE.into()));
        }
        s.tx = tx;
        s.conn += 1;
        s.away = None;
        s.datagram = None;
        let frames = Arc::new(FrameQueue::take_from(&s.frames, have));
        s.frames = frames.clone();
        s.data = Default::default();
        s.pushes = pushes;
        self.data_event(SessionEvent::Resumed, sid, &who);
        // The token it came with is the one it is known to have; those sent after it
        // stay good too, with the new one: two of the client's tries resuming with the
        // same token (overlapping reconnects, a lab check), the first's `hello` token is
        // still taken after the second wins. Older ones go.
        if let Some(i) = s.resume.iter().position(|t| same(t, token)) {
            s.resume.drain(..i);
        }
        let generation = s.conn;
        let token = Self::new_token(&mut st, sid).unwrap_or_default();
        let mut hello = Self::hello(&st, sid, &who, &settings, dispatch);
        hello["resume"] = json!(token);
        hello["resumed"] = json!(true);
        hello["backlog"] = json!(frames.pending());
        let chans: Vec<u32> = st.sessions[&sid].channels.keys().copied().collect();
        let s = &st.sessions[&sid];
        Self::pushes_again(&st, s, &mut hello);
        send(s, hello);
        for c in chans {
            send(s, Self::members_message(&st, c, &s.who));
            send(s, Self::talkers_message(&st, c, &s.who));
        }
        if dispatch {
            for a in st.alerts.values() {
                send(s, json!({"t": "sos", "sos": a.json()}));
            }
        }
        // A replay on the connection it left doesn't go on here: over, told where the
        // handset is now. (Its app waited for a `replay_end` that never came.)
        Self::end_replay_locked(&mut st, sid);
        Self::presence_changed(&mut st);
        drop(st);
        Some((sid, frames, generation))
    }

    /// A session's connection ended (`generation` the one it was on). A handset's waits
    /// the site's `resume_s` for its resume — its talk and calls ended, still in its
    /// channels and shown "reconnecting", its sound kept — unless it said `bye`; any
    /// other's ends. A connection a handset has left (resumed elsewhere) ends nothing.
    pub fn detach(&self, sid: Sid, generation: u64, bye: bool) {
        let mut st = self.st.lock_ok();
        let Some(s) = st.sessions.get(&sid) else {
            return;
        };
        if s.conn != generation {
            return;
        }
        let resume = st.settings.resume_s > 0;
        if bye {
            Self::pushes_over(&mut st, sid);
        }
        let Some(s) = st.sessions.get(&sid) else {
            return;
        };
        if s.who.handset.is_none() || bye || !resume {
            self.drop_session_locked(&mut st, sid);
        } else {
            self.stop_talk_locked(&mut st, sid, reason::talk::LINK_LOST);
            let calls = st.calls_of(sid);
            for c in calls {
                self.end_call_locked(&mut st, c, "link lost");
            }
            if let Some(s) = st.sessions.get_mut(&sid) {
                s.away = Some(Instant::now());
                s.datagram = None;
                s.data.clear();
            }
            Self::presence_changed(&mut st);
        }
        drop(st);
    }

    /// Ends every session of handset `id` at once (revoked, removed, a new credential).
    pub(super) fn handset_end(&self, id: &str, why: &str) {
        let mut st = self.st.lock_ok();
        for s in Self::handset_sessions(&st, id) {
            self.end_session_locked(&mut st, s, why);
        }
        drop(st);
    }

    /// Every connected driver's and person's assigned channels found again (a channel
    /// renamed, made, removed): each session follows its record.
    pub(super) fn regrant(&self) {
        self.regrant_people();
        let ids: BTreeSet<String> = self
            .st
            .lock_ok()
            .sessions
            .values()
            .filter_map(|s| s.who.handset.as_ref().filter(|h| h.driver.is_some()))
            .map(|h| h.id.clone())
            .collect();
        for id in ids {
            self.handset_follow(&id);
        }
    }

    /// Whether every session `of` gives (one record's: a handset's, a person's) is `who`
    /// already, so there is nothing to follow: a channel made or changed that touches no
    /// assignment then costs no store read for each one connected.
    pub(super) fn follows(&self, who: &Who, of: impl Fn(&State) -> Vec<Sid>) -> bool {
        let st = self.st.lock_ok();
        of(&st).iter().all(|sid| {
            let now = &st.sessions[sid].who;
            now.key() == who.key()
                && now.name == who.name
                && now.roles == who.roles
                && now.handset == who.handset
                && now.person == who.person
                && now.host_dispatch == who.host_dispatch
                && now.granted == who.granted
                && now.listen_only == who.listen_only
                && now.talk_off == who.talk_off
                && now.talk_default == who.talk_default
                && now.direct == who.direct
        })
    }

    /// Handset `id`'s record changed (its driver, its name, its channels' names): its
    /// live sessions become who it is now at once. Another person (a driver changed or
    /// cleared): talk and calls ended, every channel the old assignment put it in left,
    /// those it may no longer be in left, a fresh `hello`, the new driver's channels
    /// joined. The same person: the assignment's channels followed (left where no longer
    /// assigned and not otherwise allowed, joined where newly assigned, talk in each as
    /// it allows now).
    pub(crate) fn handset_follow(&self, id: &str) {
        let Some(h) = self.hs.lock_ok().get(id).cloned() else {
            return self.handset_end(id, "this handset was removed");
        };
        if h.revoked {
            return self.handset_end(id, "this handset was revoked");
        }
        let who = self.handset_who(&h);
        if self.follows(&who, |st| Self::handset_sessions(st, id)) {
            return;
        }
        let settings = self.settings_followed(who.key());
        let dispatch = self.dispatch(&who);
        let mut st = self.st.lock_ok();
        for sid in Self::handset_sessions(&st, id) {
            self.follow_locked(&mut st, sid, &who, settings.as_ref(), dispatch);
        }
        Self::presence_changed(&mut st);
    }

    /// The settings kept under `key`, for sessions that become whose they are; `None`
    /// (said): they can't be read now.
    pub(super) fn settings_followed(&self, key: &str) -> Option<UserSettings> {
        self.store
            .try_user_settings(key)
            .inspect_err(|e| {
                crate::log_as(
                    self.log_name.as_deref(),
                    &format!(
                        "voice: the settings of {key} can't be read, their switches stay: {e}"
                    ),
                );
            })
            .ok()
    }

    /// Session `sid` (a handset's, a person's) becomes `who`, as its record says now:
    /// another person (a driver changed or cleared), or the same with another name, roles,
    /// dispatch, default talk channel or direct-talk rules, has its talk and calls ended,
    /// the channels the old assignment put it in left (another person's), those it may no
    /// longer be in left, a fresh `hello`, its assignment's channels joined. The same
    /// person otherwise: the assignment's channels followed (left where no longer assigned
    /// and not otherwise allowed, joined where newly assigned, talk in each as it allows
    /// now). With no `settings` (they can't be read now) the session's switches stay as
    /// they are: nothing switched off is on for it.
    pub(super) fn follow_locked(
        &self,
        st: &mut State,
        sid: Sid,
        who: &Who,
        settings: Option<&UserSettings>,
        dispatch: bool,
    ) {
        let unread;
        let settings = match settings {
            Some(s) => s,
            None => {
                unread = UserSettings {
                    switches: st.sessions[&sid].who.switches,
                    ..Default::default()
                };
                &unread
            }
        };
        // (Its record says nothing of its switches: those are its key's.)
        let who = &Who {
            switches: Self::switches_now(st, who.key(), settings.switches),
            ..who.clone()
        };
        {
            let old = st.sessions[&sid].who.clone();
            let same_person = old.key() == who.key();
            // Why it leaves a channel or its talk ends, in the words of what it is.
            let given_again = if who.person.is_some() {
                reason::talk::ACCESS_CHANGED
            } else {
                reason::talk::DRIVER_CHANGED
            };
            if same_person
                && old.roles == who.roles
                && old.name == who.name
                && old.host_dispatch == who.host_dispatch
                && old.direct == who.direct
                && old.talk_default == who.talk_default
            {
                // (Renamed handset, or its channels found again.)
                if let Some(s) = st.sessions.get_mut(&sid) {
                    s.who = who.clone();
                }
                if old.granted != who.granted {
                    let gone: Vec<u32> = st.sessions[&sid]
                        .by_driver
                        .iter()
                        .copied()
                        .filter(|c| !who.granted.contains(c))
                        .collect();
                    for c in gone {
                        if let Some(s) = st.sessions.get_mut(&sid) {
                            s.by_driver.remove(&c);
                        }
                        // Joined through the assignment, never with its password: it
                        // stays only if it may be there without it.
                        if st
                            .channels
                            .get(&c)
                            .and_then(|ch| may(who, ch, false))
                            .is_none()
                        {
                            self.leave_locked(st, sid, c, given_again);
                        }
                    }
                    self.join_granted(st, sid, &who.granted);
                }
                if old.granted != who.granted
                    || old.talk_off != who.talk_off
                    || old.listen_only != who.listen_only
                {
                    // Talk in each channel it is in as the assignment and its talk switches
                    // allow now: one no longer assigned may be listen-only for its roles,
                    // one switched off is (its talk there ends at once); one assigned it was
                    // already in, or switched on again, gets talk.
                    // (A password channel still in, not assigned, was entered with it.)
                    let why = if old.talk_off != who.talk_off {
                        reason::talk::TALK_OFF
                    } else {
                        given_again
                    };
                    let mine: Vec<u32> = st.sessions[&sid].channels.keys().copied().collect();
                    for c in mine {
                        let Some(talk) = st.channels.get(&c).and_then(|ch| may(who, ch, true))
                        else {
                            continue;
                        };
                        if let Some(s) = st.sessions.get_mut(&sid) {
                            s.channels.insert(c, talk);
                        }
                        if !talk {
                            self.talk_taken_locked(st, sid, c, why);
                        }
                    }
                    // (Its `may_talk` in each channel, as it is now.)
                    if let Some(s) = st.sessions.get(&sid) {
                        send(s, super::people::channels_message(st, who));
                    }
                }
                return;
            }
            self.stop_talk_locked(st, sid, given_again);
            let calls = st.calls_of(sid);
            for c in calls {
                self.end_call_locked(st, c, given_again);
            }
            // Every channel the old assignment put it in goes with it, Open and Guest
            // ones too.
            let assigned: Vec<u32> = if same_person {
                Vec::new()
            } else {
                st.sessions[&sid].by_driver.iter().copied().collect()
            };
            for c in assigned {
                self.leave_locked(st, sid, c, given_again);
            }
            // (Told in the `hello` below; its talk and calls have ended already.)
            let features = Self::features(st, who);
            if let Some(s) = st.sessions.get_mut(&sid) {
                s.who = who.clone();
                s.features = features;
                if !features.voice {
                    s.frames.forget(|_| true);
                }
                if !same_person {
                    s.by_driver.clear();
                    // (What waits was for the one before; the program knows sessions by
                    // whose they are.)
                    s.data.clear();
                    if let Some(p) = s.pushes {
                        st.pushes.now_of(p, who.key());
                    }
                    self.data_event(SessionEvent::Ended, sid, &old);
                    self.data_event(SessionEvent::Started, sid, who);
                }
            }
            let mine: Vec<u32> = st.sessions[&sid].channels.keys().copied().collect();
            for c in mine {
                // A password channel stays only for the same person, and only one they
                // entered with its password (not one their assignment put them in).
                let typed = same_person && !st.sessions[&sid].by_driver.contains(&c);
                // (Its name, key or dispatch permission is another in the member lists.)
                Self::members_changed(st, c);
                match st.channels.get(&c).and_then(|ch| may(who, ch, typed)) {
                    None => self.leave_locked(st, sid, c, given_again),
                    Some(talk) => {
                        if let Some(s) = st.sessions.get_mut(&sid) {
                            s.channels.insert(c, talk);
                        }
                    }
                }
            }
            // (Handsets resume; a person's sessions don't.)
            let token = who
                .handset
                .is_some()
                .then(|| Self::new_token(st, sid))
                .flatten();
            if let Some(s) = st.sessions.get(&sid) {
                let mut hello = Self::hello(st, sid, who, settings, dispatch);
                if let Some(t) = token {
                    hello["resume"] = json!(t);
                    hello["resumed"] = json!(false);
                }
                send(s, hello);
                if dispatch {
                    for a in st.alerts.values() {
                        send(s, json!({"t": "sos", "sos": a.json()}));
                    }
                }
            }
            // (What it heard and was told in a dispatch line was for who it was.)
            if !same_person || is_dispatch(&old, &st.settings) != dispatch {
                self.line_sight_changed(st, sid);
            }
            self.join_granted(st, sid, &who.granted);
        }
    }
}
