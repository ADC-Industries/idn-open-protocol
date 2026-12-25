//! The hub's quarter-second tick: half-duplex limits, the longest talk, unanswered calls.

use super::*;
use idn_voice_audio::reason;

impl Hub {
    // ---- time

    /// Every quarter second: half-duplex limits, the longest talk, unanswered calls,
    /// handsets and people's credentials past their expiry.
    pub fn tick(&self) {
        self.follow_users();
        self.handset_expire();
        self.people_expire();
        let mut st = self.st.lock_ok();
        let now = Instant::now();
        let silence = Duration::from_secs(st.settings.talk_silence_s as u64);
        let first = Duration::from_secs(st.settings.talk_first_s as u64);
        let resume_for = Duration::from_secs(st.settings.resume_s as u64);
        let over: Vec<(Sid, &'static str)> = st
            .sessions
            .iter()
            .filter_map(|(id, s)| {
                let t = s.talk.as_ref()?;
                let quiet = match t.heard {
                    Some(h) => now.duration_since(h) > silence,
                    None => t.started.elapsed() > first,
                };
                if t.until.is_some_and(|u| now >= u) {
                    Some((*id, reason::talk::TIME_LIMIT))
                } else if quiet && s.who.program != Program::Feed {
                    // (An IEM feed talks all the time and its source may go quiet; a talk
                    // source's talk ends as anyone's does: its desk may be gone.)
                    Some((*id, reason::talk::NO_SOUND))
                } else if t.started.elapsed() > MAX_TALK && s.who.program != Program::Feed {
                    // (An IEM channel's feed talks for good: it started once, at its
                    // connection, and nothing would start it again.)
                    Some((*id, reason::talk::TOO_LONG))
                } else {
                    None
                }
            })
            .collect();
        for (id, why) in over {
            self.stop_talk_locked(&mut st, id, why);
        }
        // An IEM feed recorded talks for good: its recording ended and started again every
        // ten minutes, so each is indexed (and kept within bounds).
        let roll: Vec<(Sid, Target, u32)> = st
            .sessions
            .iter()
            .filter_map(|(id, s)| {
                let t = s.talk.as_ref()?;
                (s.who.program == Program::Feed
                    && !t.recordings.is_empty()
                    && t.started.elapsed() > MAX_TALK)
                    .then(|| (*id, t.target.clone(), t.n))
            })
            .collect();
        for (id, ..) in &roll {
            self.stop_talk_locked(&mut st, *id, reason::talk::NEW_RECORDING);
        }
        let unanswered: Vec<u64> = st
            .calls
            .iter()
            .filter(|(_, c)| c.b.is_none() && c.since.elapsed() > RING_FOR)
            .map(|(k, _)| *k)
            .collect();
        for c in unanswered {
            self.end_call_locked(&mut st, c, "no answer");
        }
        st.answerable.retain(|_, t| t.elapsed() < ANSWER_WINDOW);
        // Handsets away past their resume window: ended now (§V.13).
        let gone: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.away.is_some_and(|a| a.elapsed() > resume_for))
            .map(|(id, _)| *id)
            .collect();
        for &id in &gone {
            self.drop_session_locked(&mut st, id);
        }
        self.sos_realert_locked(&mut st);
        self.enrols.lock_ok().prune();
        Self::send_members(&mut st);
        if std::mem::take(&mut st.presence_dirty) {
            self.send_presence(&st);
        }
        drop(st);
        for (id, target, n) in roll {
            let _ = self.talk_start(id, target, n);
        }
        self.tell_data_host();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};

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
        fn audit(&self, _: &str, _: &str, _: Value) {}
    }

    /// A talk source whose sound stops coming (its desk gone) holds the channel's floor no
    /// longer than anyone else; an IEM feed's talk goes on through its source's silence.
    #[test]
    fn a_talk_sources_talk_ends_without_sound_an_iem_feeds_goes_on() {
        let d = idn_common::testing::TempDir::new("voice-tick-silence");
        let store = Store::open(d.path(), None).unwrap();
        let h = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let channel = |v: Value| {
            h.put_channel(serde_json::from_value(v).unwrap())
                .unwrap()
                .id
        };
        let walkie = channel(json!({
            "id": 0, "name": "Crew", "kind": "walkie", "half_duplex": true, "limit_s": 0,
            "access": "open", "record": false,
        }));
        let iem = channel(json!({
            "id": 0, "name": "Mix", "kind": "iem", "source": "HOST (Desk)",
            "access": "open", "record": false,
        }));
        let mut kept = Vec::new();
        let mut program = |channel: u32, program: Program| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            kept.push(rx);
            let who = Who {
                name: "Desk".into(),
                feed: Some(channel),
                program,
                ..Default::default()
            };
            let (id, _) = h.connect(who, tx).unwrap();
            h.join(id, channel, None).unwrap();
            h.talk_start(id, Target::Channel(channel), 0).unwrap();
            id
        };
        let vox = program(walkie, Program::Vox);
        let feed = program(iem, Program::Feed);
        let talking = |id: Sid| h.st.lock_ok().sessions[&id].talk.is_some();
        // Their last sound just now: both talk on.
        for id in [vox, feed] {
            let mut st = h.st.lock_ok();
            let t = st.sessions.get_mut(&id).unwrap().talk.as_mut().unwrap();
            t.heard = Some(Instant::now());
        }
        h.tick();
        assert!(talking(vox) && talking(feed));
        // The site takes a talk to have ended at once, and nothing has come for a while.
        h.st.lock_ok().settings.talk_silence_s = 0;
        std::thread::sleep(Duration::from_millis(20));
        h.tick();
        assert!(!talking(vox));
        assert!(!h.st.lock_ok().floor.contains_key(&(walkie, None)));
        assert!(talking(feed));
    }
}
