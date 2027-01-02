//! The hub's quarter-second tick: half-duplex limits, the longest talk, unanswered calls.

use super::*;
use crate::model::Feature;
use idn_voice_audio::reason;

impl Hub {
    // ---- time

    /// Every quarter second: half-duplex limits, the longest talk, unanswered calls. (What is
    /// past its expiry or its retention is the clean-up's, on a thread of its own.)
    pub fn tick(&self) {
        self.guarded("the host's users", || self.follow_users());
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
        // ten minutes, so each is indexed (and kept within bounds). Its talk also starts
        // again when it isn't recorded as its channel's `record` says now. (Switched on
        // while the feed ran, nothing was recorded; off, up to ten minutes more were.) A
        // recording that doesn't start is tried again less and less often.
        let mut roll: Vec<(Sid, Target, u32)> = Vec::new();
        let mut waits: Vec<(Sid, Duration)> = Vec::new();
        for (id, s) in &st.sessions {
            let Some(t) = s.talk.as_ref().filter(|_| s.who.program == Program::Feed) else {
                continue;
            };
            let (age, recorded) = (t.started.elapsed(), !t.recordings.is_empty());
            let wait = if recorded { FEED_FOLLOWS } else { s.feed_wait };
            // (With voice off there nothing is recorded, nor would the talk start.)
            let wanted = t.target.channel().and_then(|c| {
                let x = st.channels.get(&c)?;
                Self::on(&st, &s.who, Some(c), Feature::Voice).then_some(x.record)
            });
            let changed = wanted.is_some_and(|w| w != recorded);
            let again = (recorded && age > MAX_TALK) || (changed && age > wait);
            if again {
                roll.push((*id, t.target.clone(), t.n));
            }
            if again && changed && !recorded {
                waits.push((*id, (wait * 2).min(FEED_WAIT_MAX)));
            } else if wait != s.feed_wait {
                waits.push((*id, wait));
            }
        }
        for (id, wait) in waits {
            if let Some(s) = st.sessions.get_mut(&id) {
                s.feed_wait = wait;
            }
        }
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
        self.pushes_tick(&mut st, now);
        self.sos_follow_locked(&mut st);
        self.sos_realert_locked(&mut st);
        self.enrols.lock_ok().prune();
        Self::send_members(&mut st);
        if std::mem::take(&mut st.presence_dirty) {
            self.send_presence(&st);
        }
        // (Under the same lock as their end: a packet that came in between found no talk,
        // and was lost.)
        for (id, target, n) in roll {
            let _ = self.talk_start_locked(&mut st, id, target, n, None);
        }
        drop(st);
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

    /// An IEM feed's talk follows its channel's `record` while it runs, on and off; with
    /// voice off there it is left alone.
    #[test]
    fn an_iem_feeds_recording_follows_the_channels_setting() {
        let d = idn_common::testing::TempDir::new("voice-tick-record");
        let store = Store::open(d.path(), None).unwrap();
        let h = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let mut iem: Channel = serde_json::from_value(json!({
            "id": 0, "name": "Mix", "kind": "iem", "source": "HOST (Desk)",
            "access": "open", "record": false,
        }))
        .unwrap();
        iem = h.put_channel(iem).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let who = Who {
            name: "Desk".into(),
            feed: Some(iem.id),
            program: Program::Feed,
            ..Default::default()
        };
        let (id, _) = h.connect(who, tx).unwrap();
        h.join(id, iem.id, None).unwrap();
        h.talk_start(id, Target::Channel(iem.id), 0).unwrap();
        // Its talk started at `at`: how many recordings it has, and when it started before.
        let started = |at: Instant| {
            let mut st = h.st.lock_ok();
            let t = st.sessions.get_mut(&id).unwrap().talk.as_mut().unwrap();
            let before = std::mem::replace(&mut t.started, at);
            (t.recordings.len(), before)
        };
        // A tick with the feed's talk on for a while: how many recordings it has then, and
        // whether it was started again.
        let tick = || {
            let long_ago = Instant::now() - FEED_FOLLOWS - Duration::from_secs(1);
            started(long_ago);
            h.tick();
            let (recordings, at) = started(long_ago);
            (recordings, at != long_ago)
        };
        assert_eq!(tick(), (0, false), "not recorded, as set");
        iem.record = true;
        iem = h.put_channel(iem).unwrap();
        // (A talk just started waits a little.)
        started(Instant::now());
        h.tick();
        assert_eq!(started(Instant::now()).0, 0);
        assert_eq!(tick(), (1, true), "switched on");
        assert_eq!(tick(), (1, false), "goes on");
        iem.record = false;
        iem = h.put_channel(iem).unwrap();
        assert_eq!(tick(), (0, true), "switched off");
        // Voice off for the site: nothing to record, no start again and again.
        iem.record = true;
        h.put_channel(iem).unwrap();
        h.st.lock_ok().settings.voice_on = false;
        assert_eq!(tick(), (0, false), "voice off");
    }

    /// A recording that doesn't start (the writer's queue full) is tried again after a
    /// wait that doubles, up to ten minutes; one that starts, or `record` set anew, brings
    /// the wait back.
    #[test]
    fn a_recording_that_does_not_start_is_tried_less_and_less_often() {
        let d = idn_common::testing::TempDir::new("voice-tick-record-wait");
        let store = Store::open(d.path(), None).unwrap();
        let h = Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
        let mut iem: Channel = serde_json::from_value(json!({
            "id": 0, "name": "Mix", "kind": "iem", "source": "HOST (Desk)",
            "access": "open", "record": true,
        }))
        .unwrap();
        iem = h.put_channel(iem).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let who = Who {
            name: "Desk".into(),
            feed: Some(iem.id),
            program: Program::Feed,
            ..Default::default()
        };
        let (id, _) = h.connect(who, tx).unwrap();
        h.join(id, iem.id, None).unwrap();
        h.talk_start(id, Target::Channel(iem.id), 0).unwrap();
        // The talk left with no recording, as when its file couldn't be queued.
        let lose = || {
            let mut st = h.st.lock_ok();
            let t = st.sessions.get_mut(&id).unwrap().talk.as_mut().unwrap();
            t.recordings.clear();
            t.rec = None;
        };
        // Whether a tick starts a talk `age` old again.
        let again = |age: Duration| {
            let at = Instant::now() - age;
            let started = |at: Option<Instant>| {
                let mut st = h.st.lock_ok();
                let t = st.sessions.get_mut(&id).unwrap().talk.as_mut().unwrap();
                if let Some(at) = at {
                    t.started = at;
                }
                t.started
            };
            started(Some(at));
            h.tick();
            started(None) != at
        };
        let second = Duration::from_secs(1);
        lose();
        let mut wait = FEED_FOLLOWS;
        for _ in 0..10 {
            assert!(!again(wait - second), "{wait:?}: too soon");
            assert!(again(wait + second), "{wait:?}");
            lose();
            wait = (wait * 2).min(FEED_WAIT_MAX);
        }
        assert_eq!(wait, FEED_WAIT_MAX);
        // `record` set anew: the short wait again.
        iem.record = false;
        iem = h.put_channel(iem).unwrap();
        iem.record = true;
        h.put_channel(iem).unwrap();
        assert!(again(FEED_FOLLOWS + second));
        // That one was recorded: the wait is the short one when it is lost again.
        assert!(!again(second));
        lose();
        assert!(again(FEED_FOLLOWS + second));
    }
}
