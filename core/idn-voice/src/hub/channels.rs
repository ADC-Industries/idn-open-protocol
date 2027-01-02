//! Channels: their administration (made, changed, removed), joining and leaving, and member lists.

use super::*;
use crate::model::Feature;
use idn_voice_audio::reason;

/// Why sessions of the site's users end once the site couldn't be asked for longer than its
/// last word may be believed ([`Host::vouches`]).
const SITE_AWAY: &str = "the site's Site Manager hasn't answered for too long";

impl Hub {
    // ---- administration

    /// A channel made or changed: members who may no longer be in it are taken out.
    pub fn put_channel(&self, c: Channel) -> std::io::Result<Channel> {
        let _admin = self.admin.lock_ok();
        let c = self.store.put_channel(c)?;
        let mut st = self.st.lock_ok();
        let before = st.channels.insert(c.id, c.clone());
        // Recording switched on or off: its feed follows at once, however long it waited.
        if before.as_ref().is_some_and(|b| b.record != c.record) {
            for s in st.sessions.values_mut() {
                if s.who.feed == Some(c.id) {
                    s.feed_wait = FEED_FOLLOWS;
                }
            }
        }
        // A password channel keeps who came in with its password while that password
        // stays; a password set or changed, or access changed away from it, takes out
        // whoever isn't let in otherwise.
        let pw_ok = matches!(
            (before.as_ref().map(|b| &b.access), &c.access),
            (Some(Access::Password { hash: a }), Access::Password { hash: b }) if a == b
        );
        // Made a dispatch line, or one no more: what is being said there now was started
        // under the other rule.
        if before
            .as_ref()
            .is_some_and(|b| b.dispatch_line != c.dispatch_line)
        {
            self.end_talks_in(&mut st, c.id, reason::talk::ACCESS_CHANGED);
            Self::members_changed(&mut st, c.id);
        }
        let out: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.channels.contains_key(&c.id))
            .filter(|(_, s)| may(&s.who, &c, pw_ok).is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in out {
            self.leave_locked(&mut st, id, c.id, reason::talk::ACCESS_CHANGED);
        }
        // Talk rights may have changed: each member's own.
        let ids: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.channels.contains_key(&c.id))
            .map(|(i, _)| *i)
            .collect();
        for id in ids {
            let talk = may(&st.sessions[&id].who, &c, true).unwrap_or(false);
            if let Some(s) = st.sessions.get_mut(&id) {
                s.channels.insert(c.id, talk);
            }
            // Talk taken away (or the channel made IEM): a talk there ends now.
            if !talk {
                self.talk_taken_locked(&mut st, id, c.id, reason::talk::ACCESS_CHANGED);
            }
        }
        if before
            .as_ref()
            .is_some_and(|b| (b.voice, b.messaging) != (c.voice, c.messaging))
        {
            self.switches_follow(&mut st);
        }
        self.datagrams_used_now(&st);
        Self::broadcast_channels(&st);
        drop(st);
        // A channel renamed (or made stricter) is in a driver's assignment, or no longer.
        self.regrant();
        Ok(c)
    }

    pub fn remove_channel(&self, id: u32) -> std::io::Result<bool> {
        let _admin = self.admin.lock_ok();
        let had = self.store.remove_channel(id)?;
        let mut st = self.st.lock_ok();
        let ids: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.channels.contains_key(&id))
            .map(|(i, _)| *i)
            .collect();
        for s in ids {
            self.leave_locked(&mut st, s, id, "channel removed");
        }
        st.channels.remove(&id);
        st.floor.retain(|(c, _), _| *c != id);
        self.datagrams_used_now(&st);
        Self::broadcast_channels(&st);
        drop(st);
        self.regrant();
        Ok(had)
    }

    pub fn put_settings(&self, s: Settings) -> std::io::Result<()> {
        s.check().map_err(idn_common::err::other)?;
        // (The store, the budget and the running settings under one lock, so two saves
        // at once leave all three agreeing.)
        let _admin = self.admin.lock_ok();
        self.may_save_settings()?;
        self.store.put_settings(&s)?;
        self.apply_settings(s);
        *self.settings_error.lock_ok() = None;
        Ok(())
    }

    /// The running hub on settings `s`. (Under `admin`.)
    pub(super) fn apply_settings(&self, s: Settings) {
        self.budget.set_limit(s.frame_budget_mb as u64 * 1_000_000);
        let link = s.link;
        let mut st = self.st.lock_ok();
        // (`low_jitter_start_ms` too: a channel's own jitter start is capped by it.)
        let sound = |s: &Settings| (s.latency, s.link(), s.low_jitter_start_ms);
        let sound_changed = sound(&st.settings) != sound(&s);
        let dispatch_changed = st.settings.dispatch != s.dispatch;
        // (Whose own permission is another now.)
        let changed: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, x)| is_dispatch(&x.who, &st.settings) != is_dispatch(&x.who, &s))
            .map(|(id, _)| *id)
            .collect();
        let switched = st.settings.voice_on != s.voice_on
            || st.settings.messaging_on != s.messaging_on
            || st.settings.role_switches != s.role_switches
            || st.settings.data_on != s.data_on;
        st.settings = s;
        for id in changed {
            self.line_sight_changed(&mut st, id);
        }
        if !st.settings.data_on {
            st.sessions.values().for_each(|s| s.data.clear());
            st.pushes.drop_all();
        }
        if switched {
            self.switches_follow(&mut st);
        }
        // Who has the dispatch permission is in the presence and member lists: sent again.
        if dispatch_changed {
            Self::presence_changed(&mut st);
            let joined: BTreeSet<u32> = st
                .sessions
                .values()
                .flat_map(|s| s.channels.keys().copied())
                .collect();
            st.members_dirty.extend(joined);
        }
        self.datagrams_used_now(&st);
        // The latency mode or the jitter advice changed: every session is told (a
        // `settings` message, then its channels with their modes, frame lengths and
        // jitter), for its next talks (a talk on keeps its mode).
        if sound_changed {
            let m = Self::site_settings_message(&st);
            for x in st.sessions.values() {
                send(x, m.clone());
            }
            Self::broadcast_channels(&st);
        }
        // `link` turned off: the sessions on the link end; turned on or off, the ones
        // on the WebSocket are told (§V.14). Only a change counts.
        if self
            .link_on
            .send_if_modified(|on| std::mem::replace(on, link) != link)
        {
            self.link_changed.send_modify(|n| *n += 1);
        }
    }

    /// Whether any sound may come as datagrams now (the settings or a channel changed).
    fn datagrams_used_now(&self, st: &State) {
        self.datagrams_used.store(
            uses_datagrams(&st.settings, st.channels.values()),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(super) fn channel_list(st: &State, who: &Who) -> Value {
        let list: Vec<Value> = st
            .channels
            .values()
            .filter_map(|c| {
                // Password channels are listed for everyone who could enter them that way.
                let talk = may(who, c, true)?;
                let mut v = c.public();
                v["may_talk"] = json!(talk);
                // (For this person: the site's, the channel's and their own switches.)
                for f in [Feature::Voice, Feature::Messaging] {
                    v[f.as_str()] = json!(Self::on(st, who, Some(c.id), f));
                }
                // Its mode (its own, else the site's) and the frame length its talks
                // are coded in (§V.8).
                let latency = st.settings.latency_of(c);
                v["latency"] = json!(latency.as_str());
                v["frame_ms"] = json!(latency.frame_ms());
                // (In the low-latency modes, no more than `low_jitter_start_ms`.)
                let start = st.settings.jitter_start(c.jitter_start_ms, latency);
                v["jitter_start_ms"] = json!(start);
                v["jitter_max_ms"] = json!(st.settings.jitter_max(c.jitter_max_ms, start));
                v["needs_password"] = json!(
                    matches!(c.access, Access::Password { .. })
                        && !who.admin
                        && !who.granted.contains(&c.id)
                );
                Some(v)
            })
            .collect();
        json!(list)
    }

    fn broadcast_channels(st: &State) {
        for s in st.sessions.values() {
            send(s, people::channels_message(st, &s.who));
        }
    }

    // ---- channels

    /// Whether session `id` may ask for one more join now, counted: [`JOINS_PER_MINUTE`],
    /// or twice the site's channels where that is more. (No such session: the join says so.)
    pub(crate) fn may_join(&self, id: Sid) -> Result<(), Refusal> {
        let mut st = self.st.lock_ok();
        let limit = JOINS_PER_MINUTE.max(2 * st.channels.len());
        match st.sessions.get_mut(&id) {
            Some(s) => match s.joins.allow(Some(limit)) {
                true => Ok(()),
                false => Err(Code::TooMany.why("too many joins: wait a minute")),
            },
            None => Ok(()),
        }
    }

    /// Session `id` into `channel`: for its sound or its texts, whichever is on for it
    /// there (a channel's program: its sound); refused (`turned_off`) with neither.
    pub fn join(&self, id: Sid, channel: u32, password: Option<&str>) -> Result<(), Refusal> {
        // The password checked with the hub let go (Argon2: tens of ms; under the lock,
        // every session's sound waited, and a guest's tries stopped all talk; a bug
        // round).
        let hash = match self
            .st
            .lock_ok()
            .channels
            .get(&channel)
            .map(|c| c.access.clone())
        {
            Some(Access::Password { hash }) => Some(hash),
            Some(_) => None,
            None => return Err(Code::NotFound.why("no such channel")),
        };
        let pw_given_ok = match (&hash, password) {
            (Some(h), Some(p)) => idn_web::verify_password(h, p),
            _ => false,
        };
        let mut st = self.st.lock_ok();
        if let Some(who) = st.sessions.get(&id).map(|s| &s.who) {
            let texts = who.feed.is_none() && Self::on(&st, who, Some(channel), Feature::Messaging);
            if !texts {
                Self::need(&st, who, Some(channel), Feature::Voice)?;
            }
        }
        let pw_ok = match st.channels.get(&channel).map(|c| &c.access) {
            // (The same password as checked: changed meanwhile, checked again next time.)
            Some(Access::Password { hash: now }) => pw_given_ok && hash.as_ref() == Some(now),
            _ => true,
        };
        self.join_locked(&mut st, id, channel, pw_ok).map(|_| ())
    }

    /// `id` into `channel`, `pw_ok` whether its password counts as given: whether it may
    /// talk there.
    pub(super) fn join_locked(
        &self,
        st: &mut State,
        id: Sid,
        channel: u32,
        pw_ok: bool,
    ) -> Result<bool, Refusal> {
        let Some(c) = st.channels.get(&channel).cloned() else {
            return Err(Code::NotFound.why("no such channel"));
        };
        let Some(s) = st.sessions.get(&id) else {
            return Err(gone());
        };
        let Some(talk) = may(&s.who, &c, pw_ok || s.who.admin) else {
            return Err(if matches!(c.access, Access::Password { .. }) {
                Code::CodeWrong.why("wrong password")
            } else {
                Code::NotAllowed.why("not allowed in this channel")
            });
        };
        // (One in it already takes no more room.)
        let was = s.channels.get(&channel).copied();
        let inside = was.is_some();
        let members = st
            .sessions
            .values()
            .filter(|x| x.channels.contains_key(&channel))
            .count();
        if !inside && members >= MAX_MEMBERS {
            return Err(Code::TooMany.why("the channel is full"));
        }
        if let Some(s) = st.sessions.get_mut(&id) {
            s.channels.insert(channel, talk);
        }
        // (Joined again with the same right: nothing changed for the others. Each such join
        // had the whole list sent to every member.)
        if was != Some(talk) {
            Self::members_changed(st, channel);
        }
        // The one joining has the list at once; the others at the next tick.
        if let Some(s) = st.sessions.get(&id) {
            send(s, Self::members_message(st, channel, &s.who));
            send(
                s,
                json!({"t": "joined", "channel": channel, "may_talk": talk}),
            );
            send(s, Self::talkers_message(st, channel, &s.who));
        }
        Ok(talk)
    }

    /// Every few seconds, the signed-in sessions as the site has their users now: one
    /// removed, whose password changed since it started, or whose login has ended (logged
    /// out, past its time), is ended at once; one whose roles
    /// changed has the new ones (and leaves channels it may no longer be in). A session
    /// signed in with a site token, or the site program's key, has that asked about again
    /// instead: one that no longer holds (expired, withdrawn, changed, its user gone)
    /// closes it. A socket kept its admin and roles from its start for good, whatever the
    /// site did, and outlasted a password change (wide run
    /// 2026-12-03); one with the program's key, its rights after the key changed.
    pub(super) fn follow_users(&self) {
        {
            let mut t = self.users_checked.lock_ok();
            if t.elapsed() < Duration::from_secs(5) {
                return;
            }
            *t = Instant::now();
        }
        // (Handsets aren't site accounts: their identity follows their record, §V.13, as
        // a program's person's does. The site's program isn't one either: its key is
        // followed, as a site token is.)
        let followed = |s: &Session| {
            s.who.user
                && s.who.feed.is_none()
                && s.who.handset.is_none()
                && s.who.person.is_none()
                && !s.who.api
                && s.who.site_token.is_none()
        };
        let (names, logins, tokens) = {
            let st = self.st.lock_ok();
            let names: BTreeSet<String> = st
                .sessions
                .values()
                .filter(|s| followed(s))
                .map(|s| s.who.name.clone())
                .collect();
            let logins: Vec<(Sid, StillIn)> = st
                .sessions
                .iter()
                .filter(|(_, s)| followed(s))
                .filter_map(|(id, s)| Some((*id, s.who.login.clone()?)))
                .collect();
            let tokens: Vec<(Sid, Held)> = st
                .sessions
                .iter()
                .filter_map(|(id, s)| Some((*id, held(s)?)))
                .collect();
            (names, logins, tokens)
        };
        // (Asked of the host with the hub let go: it may read its files.)
        let vouches = self.host.vouches();
        let tokens: Vec<(Sid, Held, Option<crate::User>)> = tokens
            .into_iter()
            .filter_map(|(id, t)| {
                let u = match &t {
                    Held::Token(t) => self.host.site_token(&t.0),
                    // (Not told now, while the site's last word holds: left as it is.)
                    Held::Program(k) => match self.program_user(&k.0) {
                        Err(_) if vouches => return None,
                        u => u.unwrap_or_default(),
                    },
                };
                Some((id, t, u))
            })
            .collect();
        if !tokens.is_empty() {
            let mut st = self.st.lock_ok();
            for (id, t, u) in tokens {
                // (A session gone, or another since, is left alone.)
                if st.sessions.get(&id).and_then(held).as_ref() != Some(&t) {
                    continue;
                }
                let why = match t {
                    Held::Token(_) => "your sign-in token expired or was withdrawn",
                    Held::Program(_) => "the site's key for programs changed or was withdrawn",
                };
                match u {
                    None if !vouches => self.end_expected_back_locked(&mut st, id, SITE_AWAY),
                    None => self.end_session_locked(&mut st, id, why),
                    Some(u) => self.user_now_locked(&mut st, id, &u),
                }
            }
        }
        if names.is_empty() {
            return;
        }
        if !vouches {
            let mut st = self.st.lock_ok();
            let ids: Vec<Sid> = st
                .sessions
                .iter()
                .filter(|(_, s)| followed(s))
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                self.end_expected_back_locked(&mut st, id, SITE_AWAY);
            }
            return;
        }
        // (Before the password stamps: a changed password, which ends the logins too, is
        // what its sessions are told.)
        let logged_out: BTreeSet<Sid> = logins
            .into_iter()
            .filter(|(_, l)| !(l.0)())
            .map(|(id, _)| id)
            .collect();
        let users = self.host.users();
        let stamps: HashMap<String, Option<u64>> = names
            .into_iter()
            .map(|n| {
                let s = self.host.password_stamp(&n);
                (n, s)
            })
            .collect();
        let mut st = self.st.lock_ok();
        let ids: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| followed(s))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(s) = st.sessions.get(&id) else {
                continue;
            };
            let name = s.who.name.clone();
            // (A session started since the stamps were read is checked next time.)
            let password_changed = stamps
                .get(&name)
                .is_some_and(|now| *now != s.who.password_stamp);
            match users.iter().find(|u| u.name == name) {
                None => self.end_session_locked(&mut st, id, "your account was removed"),
                Some(_) if password_changed => {
                    self.end_session_locked(&mut st, id, "your password was changed")
                }
                // (It went on hearing and talking as the user after the logout.)
                Some(_) if logged_out.contains(&id) => {
                    self.end_session_locked(&mut st, id, people::EXPIRED)
                }
                Some(u) => self.user_now_locked(&mut st, id, u),
            }
        }
    }

    /// Session `id`'s user as the site has them now (`u`): roles or administrator
    /// changed, it has the new ones and leaves the channels it may no longer be in.
    /// Who the site program's key `key` signs in now: `None` once it is no program's
    /// (changed or withdrawn); `Err`: that can't be told now.
    fn program_user(&self, key: &str) -> Result<Option<crate::User>, Refusal> {
        let Ok(v) = axum::http::HeaderValue::from_str(&format!("Bearer {key}")) else {
            return Ok(None);
        };
        let mut h = axum::http::HeaderMap::new();
        h.insert(axum::http::header::AUTHORIZATION, v);
        let program = self.host.is_program(&h);
        match program.then(|| self.host.session_user(&h)).flatten() {
            None => self.host.unanswered(&h).map_or(Ok(None), Err),
            u => Ok(u),
        }
    }

    fn user_now_locked(&self, st: &mut State, id: Sid, u: &crate::User) {
        let Some(s) = st.sessions.get_mut(&id) else {
            return;
        };
        if s.who.admin == u.admin && s.who.roles == u.roles {
            return;
        }
        let was = s.who.clone();
        s.who.admin = u.admin;
        s.who.roles = u.roles.clone();
        let who = s.who.clone();
        let mine: Vec<u32> = s.channels.keys().copied().collect();
        // Each channel it is in, as put_channel does: in a password channel it came in
        // with the password (kept while that stays), and talking there is what its roles
        // allow now (a role change kicked password members, and a
        // talk right taken away stayed).
        for c in mine {
            // (Whether it has the dispatch permission is in the member list.)
            Self::members_changed(st, c);
            let now = st.channels.get(&c).and_then(|ch| may(&who, ch, true));
            let Some(talk) = now else {
                self.leave_locked(st, id, c, "your role changed");
                continue;
            };
            if let Some(s) = st.sessions.get_mut(&id) {
                s.channels.insert(c, talk);
            }
            if !talk {
                self.talk_taken_locked(st, id, c, "your role changed");
            }
        }
        if is_dispatch(&was, &st.settings) != is_dispatch(&who, &st.settings) {
            self.line_sight_changed(st, id);
        }
        // (A role may switch voice or messaging.)
        if st.sessions[&id].features != Self::features(st, &who) {
            self.switches_follow(st);
        }
    }

    /// Talk in `channel` taken from `id` (it stays a member): a talk there ends; an
    /// all-call goes on in its other channels but lets this one's floor go, and the
    /// channel's members are told its talkers. An all-call kept a half-duplex channel's
    /// floor after its talk right there was gone (wide run 2026-12-03).
    pub(super) fn talk_taken_locked(&self, st: &mut State, id: Sid, channel: u32, why: &str) {
        let target = st
            .sessions
            .get(&id)
            .and_then(|s| s.talk.as_ref())
            .map(|t| t.target.clone());
        if target.as_ref().and_then(Target::channel) == Some(channel) {
            self.stop_talk_locked(st, id, why);
        }
        Self::let_floor_go(st, id, channel);
        if target == Some(Target::All) {
            // (Not reached again if the talk right comes back during it.)
            if let Some(t) = st.sessions.get_mut(&id).and_then(|s| s.talk.as_mut()) {
                self.unreach(t, channel);
            }
            Self::send_talkers(st, channel, None);
        }
    }

    /// Talk `t` no longer reaches `channel`: its recording there ends now, the others going
    /// on (it kept the talk's frames after the caller left the channel, or could no longer
    /// talk there).
    pub(super) fn unreach(&self, t: &mut Talk, channel: u32) {
        t.reach.remove(&channel);
        let k = t.recordings.iter().position(|r| r.channel == Some(channel));
        if let Some(k) = k
            && let Some(file) = t
                .rec
                .as_mut()
                .and_then(|r| r.finish_one(t.recordings[k].id))
        {
            let mut tr = t.recordings.remove(k);
            if t.rec.as_ref().is_some_and(|r| r.ids().is_empty()) {
                t.rec = None;
            }
            tr.end_ms = now_ms();
            self.store
                .put_transmission_when_recorded(move || talk::kept(tr, file.wait()));
        }
    }

    /// The floor `id` holds in `channel` (or in one of its conversations) let go.
    fn let_floor_go(st: &mut State, id: Sid, channel: u32) {
        st.floor
            .retain(|(c, _), holder| *c != channel || *holder != id);
    }

    /// `id` leaves `channel`. Told `left` also when it wasn't in it: a client whose link
    /// dropped asks on a new session, which never joined it, and waits for the answer. (It
    /// kept the command, sent it again after a later join of the channel, and was out.)
    pub fn leave(&self, id: Sid, channel: u32) {
        let mut st = self.st.lock_ok();
        let why = reason::talk::LEFT;
        let was_in = st
            .sessions
            .get(&id)
            .is_some_and(|s| s.channels.contains_key(&channel));
        self.leave_locked(&mut st, id, channel, why);
        if !was_in && let Some(s) = st.sessions.get(&id) {
            send(s, json!({"t": "left", "channel": channel, "why": why}));
        }
    }

    pub(super) fn leave_locked(&self, st: &mut State, id: Sid, channel: u32, why: &str) {
        let talking_there = st.sessions.get(&id).is_some_and(|s| {
            s.talk
                .as_ref()
                .is_some_and(|t| t.target.channel() == Some(channel))
        });
        if talking_there {
            self.stop_talk_locked(st, id, why);
        }
        // Talking on elsewhere (an all-call): this channel's floor is let go now.
        Self::let_floor_go(st, id, channel);
        let Some(s) = st.sessions.get_mut(&id) else {
            return;
        };
        let Some(could_talk) = s.channels.remove(&channel) else {
            return;
        };
        // (An all-call doesn't reach it again if joined again during it.)
        if let Some(t) = s.talk.as_mut() {
            self.unreach(t, channel);
        }
        let s = &st.sessions[&id];
        send(s, json!({"t": "left", "channel": channel, "why": why}));
        let all_call = could_talk && s.talk.as_ref().is_some_and(|t| t.target == Target::All);
        Self::members_changed(st, channel);
        // An all-call that reached this channel goes on elsewhere: its members are told
        // their talkers now, as its end won't reach them.
        if all_call {
            Self::send_talkers(st, channel, None);
        }
        // (A dispatcher talking to a driver who left the line has nobody to talk to.)
        self.settle_line(st, channel);
    }

    pub(super) fn members_changed(st: &mut State, channel: u32) {
        st.members_dirty.insert(channel);
    }

    /// Whether a session is told who others are for good (their keys): signed in, or one of
    /// the site's own programs (a channel's feed, talk source or IDN source). Not a guest,
    /// which has given a name alone and gets no presence either.
    pub(super) fn sees_keys(who: &Who) -> bool {
        who.user || who.feed.is_some()
    }

    /// Who is in `channel`, as `to` is told it, an entry a session: `members` their names,
    /// `who` the same sessions in the same order as `{name, key, dispatch}` (`key` as in
    /// [`Self::talkers_message`], null for a guest). One that may not see keys
    /// ([`Self::sees_keys`]) is told the names alone: each `key` null, no `dispatch`. In a
    /// dispatch line a driver is told of the dispatchers and themself.
    pub(super) fn members_message(st: &State, channel: u32, to: &Who) -> Value {
        let line = line::is_line(st, channel);
        let (names, who): (Vec<&str>, Vec<Value>) = st
            .sessions
            .values()
            .filter(|s| s.channels.contains_key(&channel) && s.who.feed.is_none())
            .filter(|s| {
                // (A driver is known to whoever is told of their conversation.)
                let driver = line && !is_dispatch(&s.who, &st.settings);
                line::told(&st.settings, to, channel, driver.then(|| s.who.key()))
            })
            .map(|s| {
                let w = &s.who;
                let mut v = json!({"name": w.name, "key": null});
                if Self::sees_keys(to) {
                    v["key"] = json!(w.user.then(|| w.key()));
                    v["dispatch"] = json!(is_dispatch(w, &st.settings));
                }
                (w.name.as_str(), v)
            })
            .unzip();
        json!({"t": "members", "channel": channel, "members": names, "who": who})
    }

    /// The changed channels' member lists, to their members.
    pub(super) fn send_members(st: &mut State) {
        for channel in std::mem::take(&mut st.members_dirty) {
            // One for those who see the keys, one for guests: each made once. (In a
            // dispatch line each driver's is their own.)
            let mut made: [Option<Value>; 2] = [None, None];
            let line = line::is_line(st, channel);
            for s in st
                .sessions
                .values()
                .filter(|s| s.channels.contains_key(&channel))
            {
                if line && !is_dispatch(&s.who, &st.settings) {
                    send(s, Self::members_message(st, channel, &s.who));
                    continue;
                }
                let m = made[usize::from(Self::sees_keys(&s.who))]
                    .get_or_insert_with(|| Self::members_message(st, channel, &s.who));
                send(s, m.clone());
            }
        }
    }
}

/// A credential a session holds that is asked about again ([`Hub::follow_users`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Held {
    Token(SiteToken),
    Program(SiteToken),
}

/// What `s` signed in with that is followed: a site token, or the site program's key.
fn held(s: &Session) -> Option<Held> {
    s.who
        .site_token
        .clone()
        .map(Held::Token)
        .or_else(|| s.who.program_key.clone().map(Held::Program))
}

#[cfg(test)]
mod tests {
    use crate::hub::{Hub, MAX_MEMBERS, Out, Target, Who};
    use crate::store::Store;
    use crate::{Host, LoginRefused, User};
    use idn_common::code::Code;
    use idn_common::sync::LockOk as _;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    struct NoHost;

    impl Host for NoHost {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
    }

    /// A full channel takes no one more, and a member that joins it again stays in it.
    #[test]
    fn a_member_of_a_full_channel_may_join_it_again() {
        let d = idn_common::testing::TempDir::new("voice-full");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let crew = serde_json::from_value(serde_json::json!({
            "id": 0, "name": "Crew", "kind": "walkie", "access": "guest",
        }))
        .unwrap();
        let crew = hub.put_channel(crew).unwrap().id;
        let mut kept = Vec::new();
        let mut someone = || {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            kept.push(rx);
            hub.connect(Who::default(), tx).unwrap().0
        };
        let members: Vec<_> = (0..MAX_MEMBERS).map(|_| someone()).collect();
        for m in &members {
            hub.join(*m, crew, None).unwrap();
        }
        hub.join(members[0], crew, None).unwrap();
        let e = hub.join(someone(), crew, None).unwrap_err();
        assert_eq!(e.code, Code::TooMany);
    }

    /// Joins in a loop: past a minute's many they are refused, and one of a channel the
    /// session is in already has nothing sent to the others.
    #[test]
    fn joins_in_a_loop_are_limited() {
        let d = idn_common::testing::TempDir::new("voice-joins");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let crew = serde_json::from_value(serde_json::json!({
            "id": 0, "name": "Crew", "kind": "walkie", "access": "guest",
        }))
        .unwrap();
        let crew = hub.put_channel(crew).unwrap().id;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let me = hub.connect(Who::default(), tx).unwrap().0;
        hub.join(me, crew, None).unwrap();
        assert!(hub.st.lock_ok().members_dirty.contains(&crew));
        hub.tick();
        told(&mut rx);
        hub.join(me, crew, None).unwrap();
        assert!(hub.st.lock_ok().members_dirty.is_empty());
        assert!(told(&mut rx).0.iter().any(|m| m["t"] == "joined"));
        for _ in 0..crate::hub::JOINS_PER_MINUTE {
            hub.may_join(me).unwrap();
        }
        assert_eq!(hub.may_join(me).unwrap_err().code, Code::TooMany);
        // (Another session has its own count.)
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let other = hub.connect(Who::default(), tx).unwrap().0;
        hub.may_join(other).unwrap();
    }

    /// Leaving a channel the session isn't in is answered as leaving one it is in, once.
    #[test]
    fn leaving_is_always_answered() {
        let d = idn_common::testing::TempDir::new("voice-leave");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let crew = serde_json::from_value(serde_json::json!({
            "id": 0, "name": "Crew", "kind": "walkie", "access": "guest",
        }))
        .unwrap();
        let crew = hub.put_channel(crew).unwrap().id;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let me = hub.connect(Who::default(), tx).unwrap().0;
        hub.join(me, crew, None).unwrap();
        let mut left = || {
            let mut n = 0;
            while let Ok(m) = rx.try_recv() {
                if matches!(&m, crate::hub::Out::Json(v) if v["t"] == "left") {
                    n += 1;
                }
            }
            n
        };
        assert_eq!(left(), 0);
        hub.leave(me, crew);
        assert_eq!(left(), 1);
        hub.leave(me, crew);
        assert_eq!(left(), 1, "not in it any more");
    }

    /// A settings save writes the store only once a change under way is done, so two at
    /// once leave the store and the running hub with the same one.
    #[test]
    fn a_settings_save_waits_for_one_under_way_before_writing_the_store() {
        let d = idn_common::testing::TempDir::new("voice-admin");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let was = hub.settings().plain_handsets;
        let mut s = hub.settings();
        s.plain_handsets = !was;
        let under_way = hub.admin.lock_ok();
        let h2 = hub.clone();
        let t = std::thread::spawn(move || h2.put_settings(s));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            hub.store.settings().unwrap().plain_handsets,
            was,
            "the store waits"
        );
        drop(under_way);
        t.join().unwrap().unwrap();
        assert_eq!(hub.store.settings().unwrap().plain_handsets, !was);
        assert_eq!(hub.settings().plain_handsets, !was);
    }

    /// A site whose users, and its own session of bob, a test changes.
    #[derive(Default)]
    struct Site {
        users: std::sync::Mutex<Vec<User>>,
        session: std::sync::atomic::AtomicBool,
        /// It wasn't heard of for too long.
        silent: std::sync::atomic::AtomicBool,
    }

    impl Host for Site {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            self.session
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| User::with_role("bob", "operator", false))
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            self.users.lock_ok().clone()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
        fn site_token(&self, token: &str) -> Option<User> {
            match token {
                "a phone's" => Some(User::with_role("phone:7", "operator", false)),
                // (A site user's: known while the site is, and the user there.)
                "bob's" if self.vouches() => self.users().into_iter().find(|u| u.name == "bob"),
                _ => None,
            }
        }
        fn vouches(&self) -> bool {
            !self.silent.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    /// With the site not heard of for too long its users' sessions end; a handset's, and one
    /// of a token for a name that is no site user's, go on.
    #[test]
    fn only_site_users_end_with_a_site_not_heard_of() {
        let d = idn_common::testing::TempDir::new("voice-follow-silent");
        let site = Arc::new(Site::default());
        let bob = User::with_role("bob", "operator", false);
        *site.users.lock_ok() = vec![bob.clone()];
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), site.clone(), None).unwrap();
        let connect = |who: Who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (hub.connect(who, tx).unwrap().0, rx)
        };
        let (user, mut rx) = connect(crate::http::who_of(&bob));
        let (phone, _phone_rx) = connect(Who {
            site_token: Some(crate::hub::SiteToken("a phone's".into())),
            ..crate::http::who_of(&User::with_role("phone:7", "operator", false))
        });
        let record = serde_json::json!({"id": "h1", "name": "Truck 1", "created_ms": 1,
            "secret_sha256": "aa"});
        let record: crate::model::Handset = serde_json::from_value(record).unwrap();
        hub.hs.lock_ok().insert("h1".into(), record);
        let (handset, _handset_rx) = connect(Who {
            ident: Some("handset:h1".into()),
            user: true,
            handset: Some(crate::hub::HandsetTag {
                id: "h1".into(),
                name: "Truck 1".into(),
                driver: None,
                secret: "aa".into(),
            }),
            ..Default::default()
        });
        follow_now(&hub);
        assert!(hub.who(user).is_some() && hub.who(phone).is_some());
        site.silent
            .store(true, std::sync::atomic::Ordering::Relaxed);
        follow_now(&hub);
        assert_eq!(told(&mut rx).1.as_deref(), Some(super::SITE_AWAY));
        assert!(hub.who(user).is_none());
        assert!(hub.who(phone).is_some() && hub.who(handset).is_some());
    }

    /// A program that notes what became of its pushes.
    #[derive(Default)]
    struct Heard(std::sync::Mutex<Vec<crate::DataDelivery>>);

    impl crate::DataHost for Heard {
        fn request(&self, _: crate::DataRequest, _: crate::DataReply) {}
        fn session(&self, _: crate::SessionEvent, _: crate::DataFrom) {}
        fn delivered(&self, d: crate::DataDelivery) {
            self.0.lock_ok().push(d);
        }
    }

    /// Sessions ended because the site wasn't heard of for too long leave the pushes kept
    /// for their user's app, which has them once it is back, and the program isn't told
    /// they were lost; ended as the account was removed, they are lost at once. The same
    /// for a user signed in by name and with a site token.
    #[test]
    fn pushes_wait_for_a_user_whose_session_ended_with_the_site_away() {
        use crate::PushState;
        use crate::hub::{SiteToken, out::OutTx};
        use crate::pushes::DataAcks;
        use std::sync::atomic::Ordering;

        let bob = User::with_role("bob", "operator", false);
        let by_name = crate::http::who_of(&bob);
        let by_token = Who {
            site_token: Some(SiteToken("bob's".into())),
            ..by_name.clone()
        };
        for who in [by_name, by_token] {
            let d = idn_common::testing::TempDir::new("voice-away-pushes");
            let site = Arc::new(Site::default());
            *site.users.lock_ok() = vec![bob.clone()];
            let cfg = crate::VoiceConfig::new(d.path().to_path_buf());
            let v = crate::Voice::start(cfg, site.clone()).unwrap();
            let heard = Arc::new(Heard::default());
            v.set_data_host(Some(heard.clone()));
            // Its number, what it is told, and the stream its `hello` names.
            let connect = |from: Option<String>| {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let acks = DataAcks::of(Some(1), from);
                let made = v.hub.begin(who.clone(), OutTx::plain(tx), &acks);
                let (said, _) = told(&mut rx);
                let hello = said.iter().find(|m| m["t"] == "hello").unwrap();
                let from = hello["data_from"].as_str().unwrap().to_owned();
                (made.unwrap().0, rx, from)
            };
            // The topics that wait for a new session.
            let waiting = |sid| {
                let q = v.hub.data_queue(sid, 0).unwrap();
                let all = std::iter::from_fn(|| q.take(false));
                all.map(|i| serde_json::from_str::<serde_json::Value>(&i.text).unwrap())
                    .map(|m| m["topic"].as_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            };
            // (Voice's own tick may be the one that checks.)
            let ended = |sid| {
                follow_now(&v.hub);
                idn_common::testing::wait_for("the end", Duration::from_secs(5), || {
                    v.hub.who(sid).is_none()
                });
            };
            let push = |topic: &str| v.send_data(&["bob".to_owned()], topic, "{}").unwrap();
            let state = |push| v.data_state(push).unwrap()[0].state;

            let (sid, mut rx, stream) = connect(None);
            let before = push("before");
            assert_eq!((before.sessions, before.kept), (1, 0));
            site.silent.store(true, Ordering::Relaxed);
            ended(sid);
            assert_eq!(told(&mut rx).1.as_deref(), Some(super::SITE_AWAY));
            assert_eq!(state(before.push), PushState::Waiting);
            let meanwhile = push("meanwhile");
            assert_eq!((meanwhile.sessions, meanwhile.kept), (0, 1));

            site.silent.store(false, Ordering::Relaxed);
            let (sid, mut rx, again) = connect(Some(stream.clone()));
            assert_eq!(again, stream);
            assert_eq!(waiting(sid), ["before", "meanwhile"]);
            v.hub.data_acked(sid, &serde_json::json!({"seq": [1, 2]}));
            let became = |heard: &Heard| -> Vec<(u64, PushState)> {
                let all = heard.0.lock_ok();
                all.iter().map(|d| (d.push, d.state)).collect()
            };
            let both = [before.push, meanwhile.push].map(|p| (p, PushState::Delivered));
            assert_eq!(became(&heard), both, "and none told as lost");

            let lost = push("lost");
            site.users.lock_ok().clear();
            ended(sid);
            assert_ne!(told(&mut rx).1.as_deref(), Some(super::SITE_AWAY));
            assert_eq!(state(lost.push), PushState::NotInTime);
            *site.users.lock_ok() = vec![bob.clone()];
            let (sid, _rx, other) = connect(Some(stream.clone()));
            assert_ne!(other, stream);
            assert!(waiting(sid).is_empty());
        }
    }

    /// The signed-in sessions checked against the site now, not in a few seconds.
    fn follow_now(hub: &Hub) {
        let due = Instant::now().checked_sub(Duration::from_secs(6)).unwrap();
        *hub.users_checked.lock_ok() = due;
        hub.follow_users();
    }

    type Told = tokio::sync::mpsc::UnboundedReceiver<Out>;

    /// What a session was told since the last look: its messages, and why it was closed.
    fn told(rx: &mut Told) -> (Vec<serde_json::Value>, Option<String>) {
        let (mut said, mut closed) = (Vec::new(), None);
        while let Ok(o) = rx.try_recv() {
            match o {
                Out::Json(v) => said.push(v),
                Out::Close(why) => closed = Some(why),
                Out::Frame(_) => {}
            }
        }
        (said, closed)
    }

    /// A session on follows its user: with another role it stops talking and leaves the
    /// channels that role may not be in; with the account removed it ends.
    #[test]
    fn a_live_session_follows_its_users_role_and_removal() {
        let d = idn_common::testing::TempDir::new("voice-follow-role");
        let site = Arc::new(Site::default());
        let bob = User::with_role("bob", "operator", false);
        *site.users.lock_ok() = vec![bob.clone()];
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), site.clone(), None).unwrap();
        let ops = serde_json::from_value(serde_json::json!({
            "id": 0, "name": "Ops", "kind": "walkie", "record": false,
            "access": "auth", "allow": [{"role": "operator"}],
        }))
        .unwrap();
        let ops = hub.put_channel(ops).unwrap().id;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sid = hub.connect(crate::http::who_of(&bob), tx).unwrap().0;
        hub.join(sid, ops, None).unwrap();
        hub.talk_start(sid, Target::Channel(ops), 0).unwrap();
        follow_now(&hub);
        assert!(hub.st.lock_ok().sessions[&sid].talk.is_some(), "as it was");
        told(&mut rx);

        *site.users.lock_ok() = vec![User::with_role("bob", "driver", false)];
        follow_now(&hub);
        let (said, closed) = told(&mut rx);
        assert_eq!(closed, None);
        let of = |t: &str| said.iter().find(|m| m["t"] == t).unwrap();
        assert_eq!(of("talking")["on"], false);
        assert_eq!(of("left")["why"], "your role changed");
        assert!(hub.st.lock_ok().sessions[&sid].talk.is_none());
        assert_eq!(hub.who(sid).unwrap().roles, ["driver"]);
        let e = hub.join(sid, ops, None).unwrap_err();
        assert_eq!(e.code, Code::NotAllowed);

        site.users.lock_ok().clear();
        follow_now(&hub);
        assert_eq!(told(&mut rx).1.as_deref(), Some("your account was removed"));
        assert!(hub.who(sid).is_none());
    }

    /// A session ends once the login it was opened with does: Voice's own logged out, or
    /// the host's session gone.
    #[test]
    fn a_session_ends_with_its_login() {
        let d = idn_common::testing::TempDir::new("voice-follow-login");
        let site = Arc::new(Site::default());
        let bob = User::with_role("bob", "operator", false);
        *site.users.lock_ok() = vec![bob.clone()];
        let cfg = crate::VoiceConfig::new(d.path().to_path_buf());
        let v = crate::Voice::start(cfg, site.clone()).unwrap();
        let connect = |headers: &axum::http::HeaderMap| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let who = crate::http::signed_in(&v, &bob, headers);
            (v.hub.connect(who, tx).unwrap().0, rx)
        };
        // (Voice's own tick may be the one that checks.)
        let ended = |sid, rx: &mut Told| {
            follow_now(&v.hub);
            idn_common::testing::wait_for("the end", Duration::from_secs(5), || {
                v.hub.who(sid).is_none()
            });
            assert_eq!(told(rx).1.as_deref(), Some("your sign-in expired"));
        };
        let login = v.logins.create(bob.clone(), None);
        let mut own = axum::http::HeaderMap::new();
        let cookie = format!("{}={login}", idn_web::guard::VOICE.session());
        own.insert(axum::http::header::COOKIE, cookie.parse().unwrap());
        let (by_own, mut own_rx) = connect(&own);
        site.session
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (by_host, mut host_rx) = connect(&axum::http::HeaderMap::new());
        follow_now(&v.hub);
        assert!(v.hub.who(by_own).is_some() && v.hub.who(by_host).is_some());

        v.logins.remove(&login);
        ended(by_own, &mut own_rx);
        assert!(v.hub.who(by_host).is_some(), "another login's");
        site.session
            .store(false, std::sync::atomic::Ordering::Relaxed);
        ended(by_host, &mut host_rx);
    }

    /// Guests are held to `guests_all` over every address, and one leaving makes room; the
    /// signed-in aren't counted.
    #[test]
    fn guests_are_limited_over_the_whole_site() {
        let d = idn_common::testing::TempDir::new("voice-guests-all");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        hub.st.lock_ok().settings.guests_all = 2;
        let mut kept = Vec::new();
        let mut connect = |who: Who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            kept.push(rx);
            hub.connect(who, tx).map(|(sid, _)| sid)
        };
        let guest = |n: u8| Who {
            name: format!("Guest {n}"),
            guest_from: Some(std::net::IpAddr::from([192, 0, 2, n])),
            ..Default::default()
        };
        connect(crate::http::who_of(&User::with_role(
            "bob", "operator", false,
        )))
        .unwrap();
        let first = connect(guest(1)).unwrap();
        connect(guest(2)).unwrap();
        let e = connect(guest(3)).unwrap_err();
        assert!(e.text.contains("too many guests on this site"), "{e}");
        connect(crate::http::who_of(&User::with_role(
            "dan", "driver", false,
        )))
        .unwrap();
        hub.disconnect(first);
        connect(guest(3)).unwrap();
        assert!(connect(guest(4)).is_err());
    }
}
