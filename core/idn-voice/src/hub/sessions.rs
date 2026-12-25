//! Sessions: connecting, resuming, disconnecting, and a session's identity.

use super::*;
use crate::data::SessionEvent;
use idn_voice_audio::reason;

impl Hub {
    // ---- sessions

    /// A session connected: its number, after the `hello` is queued, and the queue its
    /// WebSocket's sound comes through. Refused (why): a handset whose credential stopped
    /// being its own since it was checked (revoked, enrolled again), a guest past the
    /// site's `guests_per_address` or `guests_all`; or, with [`Code::Internal`], a person
    /// whose settings can't be read now: what is switched off for them isn't known. (They
    /// were let in with everything on.)
    pub fn connect(
        &self,
        mut who: Who,
        tx: tokio::sync::mpsc::UnboundedSender<Out>,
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
            return Err("not an enrolled handset".into());
        }
        // A person's the same way (its credential withdrawn, replaced or past its time).
        let people = self.people.lock_ok();
        if let Some(p) = &who.person
            && !Self::person_live(&people, p)
        {
            return Err("your sign-in was withdrawn or has expired".into());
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
        let frames = Arc::new(FrameQueue::new(self.budget.clone()));
        let resume = who.handset.as_ref().map(|_| signin::resume_token());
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
            asked: Default::default(),
            data: Default::default(),
        };
        let mut hello = Self::hello(&st, id, &who, &settings, dispatch);
        if let Some(r) = resume {
            hello["resume"] = json!(r);
            hello["resumed"] = json!(false);
        }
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

    /// Whether a guest from `from` goes into the audit now: the first from an address in
    /// a minute does, the rest of that minute's don't.
    pub(crate) fn guest_audit_due(&self, from: std::net::IpAddr) -> bool {
        const EACH: Duration = Duration::from_secs(60);
        let mut m = self.guest_audits.lock_ok();
        m.retain(|_, at| at.elapsed() < EACH);
        if m.contains_key(&from) {
            return false;
        }
        m.insert(from, Instant::now());
        true
    }

    /// Whether another guest from `from` may connect now: `Err(why)` past the site's
    /// `guests_per_address` or `guests_all`.
    fn guest_room(st: &State, from: std::net::IpAddr) -> Result<(), String> {
        let (mut all, mut here) = (0u32, 0u32);
        for g in st.sessions.values().filter_map(|s| s.who.guest_from) {
            all += 1;
            here += u32::from(g == from);
        }
        if here >= st.settings.guests_per_address {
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
    /// it, 20 s or more for one that didn't, its `bye` queued again at every check.)
    pub(super) fn end_session_locked(&self, st: &mut State, id: Sid, why: &str) {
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
