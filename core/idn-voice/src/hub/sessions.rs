//! Sessions: connecting, resuming, disconnecting, and a session's identity.

use super::*;
use crate::data::SessionEvent;
use crate::pushes::DataAcks;
use idn_voice_audio::reason;

impl Hub {
    // ---- sessions

    /// A session connected: its number, after the `hello` is queued, and the queue its
    /// WebSocket's sound comes through. Refused (why): a handset whose credential stopped
    /// being its own since it was checked (revoked, enrolled again), a guest past the
    /// site's `guests_per_address` or `guests_all`; or, with [`Code::Internal`], a person
    /// whose settings can't be read now: what is switched off for them isn't known. (They
    /// were let in with everything on.)
    /// (`tx`: a plain channel, not bounded in bytes; a client's connection has its own.)
    pub fn connect(
        &self,
        who: Who,
        tx: tokio::sync::mpsc::UnboundedSender<Out>,
    ) -> Result<(Sid, Arc<FrameQueue>), Refusal> {
        self.connect_on(who, out::OutTx::plain(tx), &DataAcks::default())
    }

    /// [`Self::connect`] on a connection's own queue, its client acknowledging app data as
    /// `acks` says.
    fn connect_on(
        &self,
        mut who: Who,
        tx: out::OutTx,
        acks: &DataAcks,
    ) -> Result<(Sid, Arc<FrameQueue>), Refusal> {
        let dispatch = self.dispatch(&who);
        let settings = if who.user {
            self.store.try_user_settings(who.key()).map_err(|e| {
                crate::log_as(
                    self.log_name.as_deref(),
                    &format!("voice: a session refused, its settings can't be read: {e}"),
                );
                Code::Internal.why("your settings can't be read now; try again")
            })?
        } else {
            UserSettings::default()
        };
        // A handset's record checked again with the session made under the same locks: a
        // revoke in between either comes first (refused here) or finds the session.
        let hs = self.hs.lock_ok();
        if let Some(h) = &who.handset
            && !hs.get(&h.id).is_some_and(|r| {
                !r.revoked
                    && idn_open_protocol::trust::proto::same_secret(
                        h.secret.as_bytes(),
                        r.secret_sha256.as_bytes(),
                    )
            })
        {
            return Err(Code::NotSignedIn.why(crate::http::NOT_ENROLLED));
        }
        // A person's the same way (its credential withdrawn, replaced or past its time).
        let people = self.people.lock_ok();
        if let Some(p) = &who.person
            && !Self::person_live(&people, p)
        {
            return Err(Code::NotSignedIn.why("your sign-in was withdrawn or has expired"));
        }
        let mut st = self.st.lock_ok();
        drop(hs);
        drop(people);
        // Guests counted under the same lock as they are added: each one connected was
        // kept and audited without end (wide run 2026-12-03).
        if let Some(from) = who.guest_from {
            Self::guest_room(&st, from)?;
        }
        if who.answers_to(who.key()) {
            who.switches = Self::switches_now(&st, who.key(), settings.switches);
        }
        let id = st.next_sid;
        st.next_sid = st.next_sid.wrapping_add(1).max(1);
        // (A guest's holds a smaller share of the site's budget.)
        let frames = Arc::new(match who.guest_from {
            Some(_) => FrameQueue::with_part(self.budget.clone(), frames::SHARE_GUEST),
            None => FrameQueue::new(self.budget.clone()),
        });
        let resume = who.handset.as_ref().map(|_| signin::resume_token());
        let pushes = Self::pushes_opened(&mut st, None, id, &who, acks);
        let s = Session {
            who: who.clone(),
            features: Self::features(&st, &who),
            tx,
            frames: frames.clone(),
            conn: 0,
            away: None,
            resume: resume.iter().cloned().collect(),
            by_driver: BTreeSet::new(),
            channels: BTreeMap::new(),
            talk: None,
            feed_wait: FEED_FOLLOWS,
            seq: 0,
            datagram: None,
            sent: Default::default(),
            talks: Default::default(),
            calls: Default::default(),
            joins: Default::default(),
            sound: Default::default(),
            guest_recorded: 0,
            lookups: Default::default(),
            replays: Default::default(),
            replays_audited: Default::default(),
            asked: Default::default(),
            data: Default::default(),
            pushes,
        };
        let mut hello = Self::hello(&st, id, &who, &settings, dispatch);
        if let Some(r) = resume {
            hello["resume"] = json!(r);
            hello["resumed"] = json!(false);
        }
        Self::pushes_again(&st, &s, &mut hello);
        send(&s, hello);
        // A dispatcher has the SOS alerts not yet acknowledged at once (§V.13).
        if dispatch {
            for a in st.alerts.values() {
                send(&s, json!({"t": "sos", "sos": a.json()}));
            }
        }
        st.sessions.insert(id, s);
        self.data_event(SessionEvent::Started, id, &who);
        if who.user && who.feed.is_none() {
            Self::presence_changed(&mut st);
        }
        // A person of the site's program: into its assignment's channels at once.
        self.person_connected(&mut st, id);
        Ok((id, frames))
    }

    /// A session made afresh for `who`, signed in a moment ago ([`Hub::connect`]): a
    /// handset's earlier sessions taken over ([`Hub::handset_connected`]), then the record
    /// as it is now followed, a handset's or a person's. (Assigned between its sign-in and
    /// its session, it stayed who it had been until the next change.) It reads the store:
    /// off the runtime.
    pub(crate) fn begin(
        &self,
        who: Who,
        tx: out::OutTx,
        acks: &DataAcks,
    ) -> Result<(Sid, Arc<FrameQueue>), Refusal> {
        let handset = who.handset.as_ref().map(|h| h.id.clone());
        let person = who.person.as_ref().map(|p| p.id.clone());
        let made = self.connect_on(who, tx, acks)?;
        if let Some(id) = handset {
            self.handset_connected(made.0);
            self.handset_follow(&id);
        }
        if let Some(id) = person {
            self.person_follow(&id);
        }
        Ok(made)
    }

    /// Site user `name`'s account was removed: their sessions end, their direct messages,
    /// settings and switches go, and the recordings to, by or with them stay as a former
    /// user's, so whoever is given the name next has none of it. The host calls it where it
    /// removes a user (and where it makes one, for a removal it couldn't tell of). It
    /// reads and writes the store: off the runtime's threads.
    pub fn forget_user(&self, name: &str) -> std::io::Result<()> {
        // (Neither is a site user's name to remove.)
        if is_handset_key(name) || is_person_key(name) {
            return Ok(());
        }
        let _admin = self.admin.lock_ok();
        {
            let mut st = self.st.lock_ok();
            let theirs: Vec<Sid> = st
                .sessions
                .iter()
                .filter(|(_, s)| s.who.answers_to(name))
                .map(|(id, _)| *id)
                .collect();
            for id in theirs {
                self.end_session_locked(&mut st, id, "your account was removed");
            }
            st.answerable.retain(|(a, b), _| a != name && b != name);
        }
        self.store.forget_user(name)?;
        self.st.lock_ok().switched.remove(name);
        Ok(())
    }

    /// Whether a guest from `from` goes into the audit now: the first from an address in
    /// a minute does, the rest of that minute's don't.
    pub(crate) fn guest_audit_due(&self, from: std::net::IpAddr) -> bool {
        const EACH: Duration = Duration::from_secs(60);
        let mut m = self.guest_audits.lock_ok();
        m.retain(|_, at| at.elapsed() < EACH);
        // (An IPv6 host has a /64 of addresses: each was audited anew.)
        let from = idn_web::limits::address_key(from);
        if m.contains_key(&from) {
            return false;
        }
        m.insert(from, Instant::now());
        true
    }

    /// Whether another guest from `from` may connect now: `Err(why)` past the site's
    /// `guests_per_address` or `guests_all`, or once a quarter of `guests_all` (no less
    /// than `guests_per_address`) are from its IPv6 /64: one host has all of those
    /// addresses, and took every place; a venue's network is one too, so its guests get
    /// more places than one address does.
    fn guest_room(st: &State, from: std::net::IpAddr) -> Result<(), String> {
        use idn_web::limits::address_key;
        let (mut all, mut here, mut near) = (0u32, 0u32, 0u32);
        let net = address_key(from);
        for g in st.sessions.values().filter_map(|s| s.who.guest_from) {
            all += 1;
            here += u32::from(g == from);
            near += u32::from(address_key(g) == net);
        }
        let s = &st.settings;
        let net_most = (s.guests_all / 4).max(s.guests_per_address);
        if here >= s.guests_per_address || near >= net_most {
            return Err("too many guests from this address; try again later".into());
        }
        if all >= st.settings.guests_all {
            return Err("too many guests on this site; try again later".into());
        }
        Ok(())
    }

    /// Whether `id` is still a session on its connection number `conn` (a handset that
    /// resumed elsewhere leaves its old connection acting for nobody).
    pub fn is_current(&self, id: Sid, conn: u64) -> bool {
        self.st
            .lock_ok()
            .sessions
            .get(&id)
            .is_some_and(|s| s.conn == conn)
    }

    pub fn disconnect(&self, id: Sid) {
        let mut st = self.st.lock_ok();
        self.drop_session_locked(&mut st, id);
        drop(st);
    }

    /// Ends session `id` from the server's side (a handset revoked or taken over, an
    /// account removed, a password changed, a sign-in token withdrawn): its connection is
    /// sent `bye` with `why`, and the session goes now, its talk, floors and calls with
    /// it. (Ending some only by the `bye` let such a session act until its client read
    /// it, 20 s or more for one that didn't, its `bye` queued again at every check.) The
    /// pushes kept for its app go with it.
    pub(super) fn end_session_locked(&self, st: &mut State, id: Sid, why: &str) {
        Self::pushes_over(st, id);
        self.end_expected_back_locked(st, id, why);
    }

    /// [`Self::end_session_locked`] for one whose user did nothing to end it and is
    /// expected back: the pushes kept wait for its app, as after a lost link.
    pub(super) fn end_expected_back_locked(&self, st: &mut State, id: Sid, why: &str) {
        // (Before the `bye`: nothing is sent after it.)
        Self::end_replay_locked(st, id);
        if let Some(s) = st.sessions.get(&id) {
            let _ = s.tx.send(Out::Close(why.into()));
        }
        self.drop_session_locked(st, id);
    }

    /// A session ended: its replay, talk, channels and calls, then the session itself.
    pub(super) fn drop_session_locked(&self, st: &mut State, id: Sid) {
        Self::end_replay_locked(st, id);
        self.stop_talk_locked(st, id, reason::talk::LEFT);
        let chans: Vec<u32> = st
            .sessions
            .get(&id)
            .map(|s| s.channels.keys().copied().collect())
            .unwrap_or_default();
        for c in chans {
            self.leave_locked(st, id, c, reason::talk::LEFT);
        }
        let calls = st.calls_of(id);
        for c in calls {
            self.end_call_locked(st, c, "hung up");
        }
        let Some(s) = st.sessions.remove(&id) else {
            return;
        };
        if let Some(p) = s.pushes {
            st.pushes.leave(p, id.into(), Instant::now());
        }
        self.data_event(SessionEvent::Ended, id, &s.who);
        if s.who.user && s.who.feed.is_none() {
            Self::presence_changed(st);
        }
    }

    /// Session `id`'s connection on IDN's link, numbered `conn`, takes QUIC datagrams on
    /// `link` (`None`: it doesn't, or it is gone): its sound goes there while the site's
    /// `latency` is `datagram` (§V.14).
    pub(crate) fn set_datagrams(&self, id: Sid, conn: u64, link: Option<quinn::Connection>) {
        if let Some(s) = self.st.lock_ok().sessions.get_mut(&id)
            && s.conn == conn
        {
            s.datagram = link;
        }
    }

    pub fn who(&self, id: Sid) -> Option<Who> {
        self.st.lock_ok().sessions.get(&id).map(|s| s.who.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};
    use std::net::IpAddr;

    struct NoHost;

    impl Host for NoHost {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: Value) {}
    }

    /// One IPv6 host, with any number of addresses, takes a quarter of the guests' places
    /// and is audited once; a guest of another network still gets in.
    #[test]
    fn one_ipv6_network_does_not_take_every_guest_place() {
        let d = idn_common::testing::TempDir::new("voice-guest-net");
        let store = Store::open(d.path(), None).unwrap();
        let hub = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let mut kept = Vec::new();
        let mut guest = |from: String| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            kept.push(rx);
            let who = Who {
                guest_from: Some(from.parse().unwrap()),
                ..Default::default()
            };
            hub.connect(who, tx).map(|_| ())
        };
        // (More than one address gets: a venue's guests are all in one such network.)
        let tried = (0..200).map(|n| guest(format!("2001:db8:1:2::{n:x}")));
        assert_eq!(tried.filter(Result::is_ok).count(), 50);
        guest("2001:db8:1:3::1".into()).unwrap();
        guest("192.0.2.1".into()).unwrap();
        assert!(hub.guest_audit_due("2001:db8:1:2::1".parse().unwrap()));
        assert!(!hub.guest_audit_due("2001:db8:1:2::2".parse().unwrap()));
        assert!(hub.guest_audit_due("2001:db8:1:3::1".parse().unwrap()));
    }
}
