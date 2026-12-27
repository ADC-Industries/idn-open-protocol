//! Calls: ringing, answering, hanging up.

use super::*;
use crate::model::Feature;
use idn_voice_audio::reason;

impl Hub {
    // ---- calls

    pub fn call(&self, id: Sid, user: &str) -> Result<u64, Refusal> {
        let mut st = self.st.lock_ok();
        let Some(me) = st.sessions.get(&id) else {
            return Err(gone());
        };
        if !me.who.user {
            return Err(Code::NotAllowed.why("guests can't call"));
        }
        Self::need(&st, &me.who, None, Feature::Voice)?;
        if me.who.answers_to(user) {
            return Err("that's you".into());
        }
        // Whom the caller's assignment lets it call (the site's program's).
        if !people::reaches(&st, &me.who, me.who.direct.call_to, user) {
            return Err(Code::NotAllowed.why("not allowed to call them"));
        }
        Self::need_voice_of(&st, user)?;
        let Some(me) = st.sessions.get_mut(&id) else {
            return Err(gone());
        };
        // Each call rings the callee and is audited: [`CALLS_PER_MINUTE`] at most.
        if !me.calls.allow(Some(CALLS_PER_MINUTE)) {
            return Err(Code::TooMany.why("too many calls: wait a minute"));
        }
        // (People by their key: a site user's name, a handset's `driver:…`, §V.13.3.)
        let from = me.who.key().to_owned();
        let from_name = me.who.name.clone();
        let theirs: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.who.answers_to(user) && s.features.voice)
            .map(|(i, _)| *i)
            .collect();
        if theirs.is_empty() {
            return Err(Code::Conflict.why(format!("{user} isn't on")));
        }
        let cid = st.next_call;
        st.next_call += 1;
        st.calls.insert(
            cid,
            Call {
                a: id,
                b_name: user.to_owned(),
                b: None,
                since: Instant::now(),
            },
        );
        for t in theirs {
            send(
                &st.sessions[&t],
                json!({"t": "ring", "call": cid, "from": from, "name": from_name}),
            );
        }
        send(
            &st.sessions[&id],
            json!({"t": "call", "call": cid, "state": "ringing", "with": user}),
        );
        // The audit is written with the hub's lock let go: it waits for the disk or the
        // site's database, and every talker's sound goes through that lock.
        drop(st);
        self.host
            .audit(&from_name, "voice.call", json!({"from": from, "to": user}));
        Ok(cid)
    }

    pub fn answer(&self, id: Sid, cid: u64, accept: bool) -> Result<(), Refusal> {
        let mut st = self.st.lock_ok();
        let Some(me) = st.sessions.get(&id).map(|s| s.who.clone()) else {
            return Err(gone());
        };
        let Some(c) = st.calls.get_mut(&cid) else {
            return Err(Code::NotFound.why("no such call"));
        };
        if !me.answers_to(&c.b_name) || c.b.is_some() {
            return Err(Code::NotAllowed.why("not your call"));
        }
        if !accept {
            self.end_call_locked(&mut st, cid, "declined");
            return Ok(());
        }
        Self::need(&st, &me, None, Feature::Voice)?;
        let Some(c) = st.calls.get_mut(&cid) else {
            return Err(Code::NotFound.why("no such call"));
        };
        c.b = Some(id);
        let (a, b_name) = (c.a, c.b_name.clone());
        let a_name = st
            .sessions
            .get(&a)
            .map(|s| s.who.key().to_owned())
            .unwrap_or_default();
        // The callee's other sessions stop ringing.
        for (sid, s) in &st.sessions {
            if s.who.answers_to(&b_name) && *sid != id {
                send(
                    s,
                    json!({"t": "call", "call": cid, "state": "answered elsewhere", "with": a_name}),
                );
            }
        }
        if let Some(s) = st.sessions.get(&a) {
            send(
                s,
                json!({"t": "call", "call": cid, "state": "answered", "with": b_name}),
            );
        }
        if let Some(s) = st.sessions.get(&id) {
            send(
                s,
                json!({"t": "call", "call": cid, "state": "answered", "with": a_name}),
            );
        }
        // (The audit off the hub's lock, as a call's.)
        drop(st);
        self.host.audit(
            &me.name,
            "voice.answer",
            json!({"by": b_name, "from": a_name}),
        );
        Ok(())
    }

    /// `id` hangs up call `cid`. No such call of its (any more): an error, so the client
    /// that asked has an answer.
    pub fn hangup(&self, id: Sid, cid: u64) -> Result<(), Refusal> {
        let mut st = self.st.lock_ok();
        if st.calls.get(&cid).is_some_and(|c| {
            c.a == id
                || c.b == Some(id)
                || st
                    .sessions
                    .get(&id)
                    .is_some_and(|s| s.who.answers_to(&c.b_name))
        }) {
            self.end_call_locked(&mut st, cid, "hung up");
            return Ok(());
        }
        Err(Code::NotFound.why("no such call"))
    }

    pub(super) fn end_call_locked(&self, st: &mut State, cid: u64, why: &str) {
        let Some(c) = st.calls.remove(&cid) else {
            return;
        };
        let a_name = st
            .sessions
            .get(&c.a)
            .map(|s| s.who.key().to_owned())
            .unwrap_or_default();
        // Whoever was talking into it stops, and is told so (else its microphone stayed on).
        for sid in [Some(c.a), c.b].into_iter().flatten() {
            let into_it = |s: &Session| {
                s.talk
                    .as_ref()
                    .is_some_and(|t| t.target == Target::Call(cid))
            };
            if st.sessions.get(&sid).is_some_and(into_it) {
                self.stop_talk_locked(st, sid, reason::talk::CALL_ENDED);
            }
        }
        let missed = c.b.is_none() && why != "declined";
        for (_, s) in st.sessions.iter().filter(|(sid, s)| {
            **sid == c.a || Some(**sid) == c.b || (c.b.is_none() && s.who.answers_to(&c.b_name))
        }) {
            let with = if s.who.answers_to(&c.b_name) {
                &a_name
            } else {
                &c.b_name
            };
            send(
                s,
                json!({"t": "call", "call": cid, "state": "ended", "why": why, "with": with, "missed": missed}),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};

    /// A host that keeps the events Voice publishes.
    #[derive(Default)]
    struct Events(Mutex<Vec<Value>>);

    impl Host for Events {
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
        fn publish(&self, topic: &str, body: &Value, _: bool) {
            if topic == "events" {
                self.0.lock_ok().push(body.clone());
            }
        }
    }

    /// A call that ends takes the talk into it along: its talker is told (`talking` off,
    /// before the call's end) and `talk_end` is published, whoever hung up.
    #[test]
    fn a_talk_into_a_call_ends_with_it() {
        let dir = idn_common::testing::TempDir::new("voice-call-end");
        let events = Arc::new(Events::default());
        let store = Store::open(dir.path(), None).unwrap();
        let h = Hub::new(store, dir.path().to_path_buf(), events.clone(), None).unwrap();
        let connect = |name: &str| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let who = Who {
                name: name.into(),
                user: true,
                ..Default::default()
            };
            (h.connect(who, tx).unwrap().0, rx)
        };
        let ((ann, mut ann_rx), (bob, _bob_rx)) = (connect("ann"), connect("bob"));
        let call = h.call(ann, "bob").unwrap();
        h.answer(bob, call, true).unwrap();
        h.talk_start(ann, Target::Call(call), 5).unwrap();
        while ann_rx.try_recv().is_ok() {}
        assert_eq!(h.hangup(bob, call + 1).unwrap_err().code, Code::NotFound);
        h.hangup(bob, call).unwrap();
        assert_eq!(h.hangup(bob, call).unwrap_err().code, Code::NotFound);
        assert!(h.st.lock_ok().sessions[&ann].talk.is_none());
        let mut told = Vec::new();
        while let Ok(m) = ann_rx.try_recv() {
            if let Out::Json(v) = m {
                told.push(v);
            }
        }
        let off = told.iter().position(|m| m["t"] == "talking").unwrap();
        assert_eq!(told[off]["on"], false);
        assert_eq!(told[off]["n"], 5);
        assert_eq!(told[off]["why"], reason::talk::CALL_ENDED);
        let over = told.iter().position(|m| m["state"] == "ended").unwrap();
        assert!(off < over, "{told:?}");
        // (Published on a thread of its own.)
        let ends = || -> Vec<Value> {
            let all = events.0.lock_ok();
            let ends = all.iter().filter(|e| e["event"] == "talk_end");
            ends.cloned().collect()
        };
        let until = Instant::now() + Duration::from_secs(10);
        while ends().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let ends = ends();
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert_eq!(ends[0]["from"], "ann");
        assert_eq!(ends[0]["target"], json!({"call": call}));
        // Nobody talks into it after that.
        assert!(h.talk_start(ann, Target::Call(call), 6).is_err());
    }

    /// A hub of its own, kept with its folder.
    fn hub(name: &str) -> (Arc<Hub>, idn_common::testing::TempDir) {
        let dir = idn_common::testing::TempDir::new(name);
        let store = Store::open(dir.path(), None).unwrap();
        let host = Arc::new(Events::default());
        let h = Hub::new(store, dir.path().to_path_buf(), host, None).unwrap();
        (h, dir)
    }

    /// A user's session, and what it is told.
    fn session(h: &Arc<Hub>, name: &str) -> (Sid, tokio::sync::mpsc::UnboundedReceiver<Out>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let who = Who {
            name: name.into(),
            user: true,
            ..Default::default()
        };
        (h.connect(who, tx).unwrap().0, rx)
    }

    /// The `call` messages told since the last look.
    fn told(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Out>) -> Vec<Value> {
        let mut all = Vec::new();
        while let Ok(m) = rx.try_recv() {
            if let Out::Json(v) = m
                && v["t"] == "call"
            {
                all.push(v);
            }
        }
        all
    }

    /// A call turned down ends for both, as no missed call; somebody it isn't for can
    /// neither take it nor turn it down.
    #[test]
    fn a_call_is_declined_by_the_one_called_alone() {
        let (h, _dir) = hub("voice-call-declined");
        let (ann, mut ann_rx) = session(&h, "ann");
        let (bob, mut bob_rx) = session(&h, "bob");
        let (dan, _dan_rx) = session(&h, "dan");
        let call = h.call(ann, "bob").unwrap();
        for accept in [true, false] {
            let e = h.answer(dan, call, accept).unwrap_err();
            assert_eq!(e.code, Code::NotAllowed, "{accept}");
        }
        assert_eq!(told(&mut ann_rx).last().unwrap()["state"], "ringing");
        h.answer(bob, call, false).unwrap();
        for (rx, with) in [(&mut ann_rx, "bob"), (&mut bob_rx, "ann")] {
            assert_eq!(
                told(rx),
                [json!({
                    "t": "call", "call": call, "state": "ended", "why": "declined",
                    "with": with, "missed": false,
                })]
            );
        }
        // Over: nobody takes it any more.
        let e = h.answer(bob, call, true).unwrap_err();
        assert_eq!(e.code, Code::NotFound);
    }

    /// A call answered on one of a user's sessions isn't taken by another, which is told.
    #[test]
    fn a_call_is_answered_once() {
        let (h, _dir) = hub("voice-call-once");
        let (ann, _ann_rx) = session(&h, "ann");
        let (desk, _desk_rx) = session(&h, "bob");
        let (phone, mut phone_rx) = session(&h, "bob");
        let call = h.call(ann, "bob").unwrap();
        h.answer(desk, call, true).unwrap();
        let heard = told(&mut phone_rx);
        assert_eq!(heard.last().unwrap()["state"], "answered elsewhere");
        let e = h.answer(phone, call, true).unwrap_err();
        assert_eq!(e.code, Code::NotAllowed);
    }

    /// A call nobody answers rings for 30 s, then ends for both as a missed one; an
    /// answered call goes on however long it lasts.
    #[test]
    fn a_call_not_answered_is_missed_after_thirty_seconds() {
        let (h, _dir) = hub("voice-call-missed");
        let (ann, mut ann_rx) = session(&h, "ann");
        let (_bob, mut bob_rx) = session(&h, "bob");
        let (dan, mut dan_rx) = session(&h, "dan");
        let (eve, _eve_rx) = session(&h, "eve");
        let missed = h.call(ann, "bob").unwrap();
        let taken = h.call(eve, "dan").unwrap();
        h.answer(dan, taken, true).unwrap();
        let back = |by: u64| {
            for c in h.st.lock_ok().calls.values_mut() {
                c.since = Instant::now().checked_sub(Duration::from_secs(by)).unwrap();
            }
        };
        back(20);
        told(&mut ann_rx);
        told(&mut bob_rx);
        told(&mut dan_rx);
        h.tick();
        assert!(told(&mut ann_rx).is_empty());
        back(31);
        h.tick();
        for (rx, with) in [(&mut ann_rx, "bob"), (&mut bob_rx, "ann")] {
            assert_eq!(
                told(rx),
                [json!({
                    "t": "call", "call": missed, "state": "ended", "why": "no answer",
                    "with": with, "missed": true,
                })]
            );
        }
        assert!(told(&mut dan_rx).is_empty());
        assert!(h.st.lock_ok().calls.contains_key(&taken));
    }
}
