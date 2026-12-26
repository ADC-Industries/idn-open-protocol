//! What the site has switched on: voice and messaging, each for the whole site, for a
//! channel, for a role and for a person. One function answers it ([`Hub::on`]), asked
//! wherever a talk, a call, a feed, a text or a read of texts starts; a switch changed
//! while Voice runs is followed at once ([`Hub::switches_follow`]). SOS asks nothing here.

use super::*;
use crate::model::{Feature, StartOptions, SwitchesGiven};

/// Why a talk, a call or a feed ends, or was never let start: its voice was switched off.
pub const VOICE_OFF: &str = "voice switched off";

/// The longest key a switch is kept for, characters (`driver:` and a driver's id fit).
const MAX_KEY: usize = 200;

/// Whether `what` is on for `who` themself: their own switch, else their roles' (of those
/// with a rule, one "on" is enough), else on.
fn on_for(settings: &Settings, who: &Who, what: Feature) -> bool {
    if let Some(own) = who.switches.get(what) {
        return own;
    }
    let mut rules = who
        .roles
        .iter()
        .filter_map(|r| settings.role_switches.get(r)?.get(what))
        .peekable();
    rules.peek().is_none() || rules.any(|on| on)
}

impl Hub {
    /// Whether `what` is on for `who`, in `channel` when one is named: the site and the
    /// channel and the person.
    pub(super) fn on(st: &State, who: &Who, channel: Option<u32>, what: Feature) -> bool {
        Self::off_for(st, who, channel, what).is_none()
    }

    /// Where `what` is switched off for `who`, in words; none: it is on.
    fn off_for(st: &State, who: &Who, channel: Option<u32>, what: Feature) -> Option<&'static str> {
        let channel = channel.and_then(|c| st.channels.get(&c));
        if !st.settings.on(what) {
            Some("this site")
        } else if channel.is_some_and(|c| !c.on(what)) {
            Some("this channel")
        } else if !on_for(&st.settings, who, what) {
            Some("you")
        } else {
            None
        }
    }

    /// Refused (`turned_off`) where [`Hub::on`] says no.
    pub(super) fn need(
        st: &State,
        who: &Who,
        channel: Option<u32>,
        what: Feature,
    ) -> Result<(), Refusal> {
        match Self::off_for(st, who, channel, what) {
            None => Ok(()),
            Some(level) => Err(Self::turned_off(what, level)),
        }
    }

    fn turned_off(what: Feature, level: &str) -> Refusal {
        Code::TurnedOff.why(format!("{} is switched off for {level}", what.as_str()))
    }

    /// What is on for `who`, whatever the channel.
    pub(super) fn features(st: &State, who: &Who) -> Features {
        Features {
            voice: Self::on(st, who, None, Feature::Voice),
            messaging: Self::on(st, who, None, Feature::Messaging),
            data: st.settings.data_on,
        }
    }

    /// Whether voice can reach the person `key`: refused when they are on and theirs is
    /// switched off (someone who isn't on is the caller's to tell).
    pub(super) fn need_voice_of(st: &State, key: &str) -> Result<(), Refusal> {
        let mut theirs = st
            .sessions
            .values()
            .filter(|s| s.who.answers_to(key))
            .peekable();
        if theirs.peek().is_some() && !theirs.any(|s| s.features.voice) {
            return Err(Self::turned_off(Feature::Voice, "them"));
        }
        Ok(())
    }

    /// `key`'s own switches: as set since the start, else `kept` (their record as it was
    /// read, maybe before the last change).
    pub(super) fn switches_now(st: &State, key: &str, kept: Switches) -> Switches {
        st.switched.get(key).copied().unwrap_or(kept)
    }

    /// `key`'s own switches changed as `given` (nothing given: read alone), kept with their
    /// settings and followed by their sessions at once. `key` as everywhere in Voice: a
    /// site user's name, `driver:ID`, `handset:ID` or `person:ID` (those three whether or
    /// not they are known now: a driver off shift keeps theirs). Audited. On a thread that
    /// may wait (the store).
    pub fn set_switches(
        &self,
        key: &str,
        given: SwitchesGiven,
        by: &str,
    ) -> Result<Switches, Refusal> {
        if key.is_empty() || key.chars().count() > MAX_KEY || key.chars().any(char::is_control) {
            return Err(Code::BadRequest.why(format!("a key: 1 to {MAX_KEY} characters")));
        }
        if !is_handset_key(key)
            && !is_person_key(key)
            && !self.host.users().iter().any(|u| u.name == key)
        {
            return Err(Code::NotFound.why("no such person"));
        }
        let now = {
            let _admin = self.admin.lock_ok();
            // (Not read: refused, or the write would put the defaults in place of the rest.)
            let mut own = self.store.try_user_settings(key)?;
            own.switches = Self::switches_now(&self.st.lock_ok(), key, own.switches);
            let was = own.switches;
            own.switches.change(given);
            if own.switches == was {
                return Ok(was);
            }
            self.store.put_user_settings(key, &own)?;
            let mut st = self.st.lock_ok();
            st.switched.insert(key.to_owned(), own.switches);
            for s in st.sessions.values_mut() {
                if s.who.answers_to(key) {
                    s.who.switches = own.switches;
                }
            }
            self.switches_follow(&mut st);
            own.switches
        };
        self.host.audit(
            by,
            "voice.switches",
            json!({"key": key, "voice": now.voice, "messaging": now.messaging}),
        );
        Ok(now)
    }

    /// A switch changed (the site's, a channel's, a role's, a person's; the state has it
    /// already): what may no longer be ends now, and whoever has other features is told
    /// (`features`, then `channels`). Sessions and their places in channels stay, so what is
    /// switched on again works at once.
    pub(super) fn switches_follow(&self, st: &mut State) {
        let now: Vec<(Sid, Features)> = st
            .sessions
            .iter()
            .map(|(id, s)| (*id, Self::features(st, &s.who)))
            .collect();
        let mut told: Vec<Sid> = Vec::new();
        for (id, f) in now {
            if let Some(s) = st.sessions.get_mut(&id)
                && s.features != f
            {
                s.features = f;
                told.push(id);
            }
        }
        self.end_what_is_off(st);
        for id in told {
            if let Some(s) = st.sessions.get(&id) {
                let f = s.features;
                send(
                    s,
                    json!({"t": "features", "voice": f.voice, "messaging": f.messaging, "data": f.data}),
                );
                send(s, people::channels_message(st, &s.who));
            }
        }
    }

    /// Ends the talks, calls and feeds whose voice is off now, and drops the sound that
    /// waits for whoever may no longer have it.
    fn end_what_is_off(&self, st: &mut State) {
        let off: Vec<u32> = st
            .channels
            .values()
            .filter(|c| !st.settings.voice_on || !c.voice)
            .map(|c| c.id)
            .collect();
        let calls: Vec<u64> = st
            .calls
            .iter()
            .filter(|(_, c)| !Self::call_on(st, c))
            .map(|(id, _)| *id)
            .collect();
        let talking: Vec<(Sid, Target)> = st
            .sessions
            .iter()
            .filter_map(|(id, s)| Some((*id, s.talk.as_ref()?.target.clone())))
            .collect();
        for (id, target) in talking {
            let on = st.sessions[&id].features.voice
                && match &target {
                    Target::Channel(c) => !off.contains(c),
                    Target::Driver(c, key) => {
                        !off.contains(c) && Self::need_voice_of(st, key).is_ok()
                    }
                    Target::User(key) => Self::need_voice_of(st, key).is_ok(),
                    Target::Call(c) => !calls.contains(c),
                    Target::All => {
                        // (It goes on in its other channels.)
                        let reach = |st: &State| match &st.sessions[&id].talk {
                            Some(t) => t.reach.clone(),
                            None => BTreeSet::new(),
                        };
                        let gone: Vec<u32> =
                            reach(st).into_iter().filter(|c| off.contains(c)).collect();
                        for c in &gone {
                            self.talk_taken_locked(st, id, *c, VOICE_OFF);
                        }
                        gone.is_empty() || !reach(st).is_empty()
                    }
                };
            if !on {
                self.stop_talk_locked(st, id, VOICE_OFF);
            }
        }
        for c in calls {
            self.end_call_locked(st, c, VOICE_OFF);
        }
        let feeds: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.who.feed.is_some_and(|c| off.contains(&c)))
            .map(|(id, _)| *id)
            .collect();
        for id in feeds {
            self.end_session_locked(st, id, VOICE_OFF);
        }
        for s in st.sessions.values() {
            if !s.features.voice {
                s.frames.forget(|_| true);
            } else if !off.is_empty() {
                s.frames.forget(|f| off.contains(&f.channel));
            }
        }
    }

    /// Whether both sides of `c` have voice on: who called, and who answered (while it
    /// rings: anyone it rings for).
    fn call_on(st: &State, c: &Call) -> bool {
        let on = |id: &Sid| st.sessions.get(id).is_none_or(|s| s.features.voice);
        on(&c.a)
            && match &c.b {
                Some(b) => on(b),
                None => Self::need_voice_of(st, &c.b_name).is_ok(),
            }
    }

    /// The channels whose programs run (in-ear feeds, talk sources, channels as sources):
    /// those with voice on, none while the site's is off.
    pub fn feed_channels(&self) -> Vec<Channel> {
        let st = self.st.lock_ok();
        st.channels
            .values()
            .filter(|c| st.settings.voice_on && c.voice)
            .cloned()
            .collect()
    }

    /// Voice started with `given`: what differs from the last start's sets its switch
    /// ([`Settings::start_with`]), kept in the settings. While those can't be read it counts
    /// for now, and is taken up with them once they are.
    pub(crate) fn take_start_options(&self, given: StartOptions) -> Result<(), Refusal> {
        if !given.runs() {
            return Err(Code::BadRequest.why("voice or messaging: one of the two is on"));
        }
        let _edit = self.edits.lock_ok();
        self.read_settings_again();
        let _admin = self.admin.lock_ok();
        let mut s = self.settings();
        if s.start_with(given) {
            if self.settings_error().is_none() {
                self.store.put_settings(&s)?;
            }
            self.apply_settings(s);
        }
        Ok(())
    }
}

impl crate::Voice {
    /// The options this start was made with: `voice` and `messaging` (left out: as
    /// `voice`). Call it once after each start, off the runtime's threads (the store).
    /// Each is applied only where it differs from the option of the last start, both at the
    /// first: a switch changed while Voice ran survives a restart with the same options.
    /// What is on for the site then. With both off Voice isn't to be started
    /// ([`StartOptions::runs`]): refused.
    pub fn start_options(&self, given: StartOptions) -> Result<Features, Refusal> {
        self.hub.take_start_options(given)?;
        self.sync_feeds();
        let s = self.hub.settings();
        Ok(Features {
            voice: s.voice_on,
            messaging: s.messaging_on,
            data: s.data_on,
        })
    }

    /// The channels' programs started and stopped as the channels and the voice switches
    /// ask now: called after a change of either made on the hub itself (the HTTP API does
    /// it by itself).
    pub fn sync_feeds(&self) {
        self.feeds.sync(|| self.hub.feed_channels());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};
    use tokio::sync::mpsc::UnboundedReceiver;

    struct Site;

    impl Host for Site {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            ["ann", "bob"]
                .map(|n| User {
                    name: n.into(),
                    roles: Vec::new(),
                    admin: false,
                })
                .into()
        }
        fn audit(&self, _: &str, _: &str, _: Value) {}
    }

    fn hub(d: &idn_common::testing::TempDir) -> Arc<Hub> {
        let store = Store::open(d.path(), None).unwrap();
        Hub::new(store, d.path().to_path_buf(), Arc::new(Site), None).unwrap()
    }

    fn channel(h: &Hub, name: &str) -> Channel {
        let c = json!({"id": 0, "name": name, "kind": "walkie", "access": "open"});
        h.put_channel(serde_json::from_value(c).unwrap()).unwrap()
    }

    fn user(name: &str) -> Who {
        Who {
            name: name.into(),
            user: true,
            ..Default::default()
        }
    }

    fn connect(h: &Hub, who: Who, channels: &[u32]) -> (Sid, UnboundedReceiver<Out>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (id, _) = h.connect(who, tx).unwrap();
        for c in channels {
            h.join(id, *c, None).unwrap();
        }
        (id, rx)
    }

    /// The JSON that came since last asked.
    fn told(rx: &mut UnboundedReceiver<Out>) -> Vec<Value> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|o| match o {
                Out::Json(v) => Some(v),
                _ => None,
            })
            .collect()
    }

    fn site(h: &Hub, voice: bool, messaging: bool) {
        let mut s = h.settings();
        (s.voice_on, s.messaging_on) = (voice, messaging);
        // (Every alert of these rounds is told: none held back for its minute.)
        s.sos_per_min = 600;
        h.put_settings(s).unwrap();
    }

    fn given(v: Value) -> SwitchesGiven {
        serde_json::from_value(v).unwrap()
    }

    /// Whether `r` went through; refused, it is as switched off.
    fn went<T: std::fmt::Debug>(r: Result<T, Refusal>) -> bool {
        if let Err(e) = &r {
            assert_eq!(e.code, Code::TurnedOff, "{e}");
        }
        r.is_ok()
    }

    /// In every mix of the site's and the channel's switches a talk needs both of voice,
    /// a text both of messaging, a join one of the two; and an SOS reaches dispatch with
    /// its text in all of them.
    #[test]
    fn an_sos_goes_through_whatever_is_switched_off() {
        let d = idn_common::testing::TempDir::new("voice-switches-sos");
        let h = hub(&d);
        let mut c = channel(&h, "Crew");
        let dispatcher = Who {
            admin: true,
            ..user("ann")
        };
        let (ann, mut ann_rx) = connect(&h, dispatcher, &[c.id]);
        let (bob, _bob_rx) = connect(&h, user("bob"), &[]);
        let kim = serde_json::from_value(json!({"id": "K1", "name": "Kim"})).unwrap();
        let r = h.person_put(kim, false, None, false, "test").unwrap();
        let kim = h
            .person_by_credential(r["credential"].as_str().unwrap())
            .unwrap();
        let (kim, mut kim_rx) = connect(&h, h.person_who(&kim), &[]);
        let to = Target::Channel(c.id);
        for mix in 0..16 {
            let on = |bit: u32| mix & (1 << bit) != 0;
            site(&h, on(0), on(1));
            (c.voice, c.messaging) = (on(2), on(3));
            h.put_channel(c.clone()).unwrap();
            let (voice, messaging) = (on(0) && on(2), on(1) && on(3));
            told(&mut ann_rx);
            assert_eq!(went(h.talk_start(ann, to.clone(), 1)), voice, "{mix}");
            h.talk_stop(ann);
            assert_eq!(went(h.message(ann, &to, "hi")), messaging, "{mix}");
            assert_eq!(went(h.history(ann, &to)), messaging, "{mix}");
            assert_eq!(went(h.post(c.id, "cue", "hi")), messaging, "{mix}");
            assert_eq!(went(h.join(bob, c.id, None)), voice || messaging, "{mix}");
            h.leave(bob, c.id);
            let id = h.sos(kim, None, "roll-over at gate 2").unwrap();
            let got = told(&mut ann_rx);
            let sos = got.iter().find(|m| m["t"] == "sos").expect("the alert");
            assert_eq!(sos["sos"]["id"], id, "{mix}");
            assert_eq!(sos["sos"]["text"], "roll-over at gate 2", "{mix}");
            h.sos_ack(id, "ann", Some(ann)).unwrap();
            let got = told(&mut kim_rx);
            assert!(got.iter().any(|m| m["t"] == "sos_ack"), "{mix}");
        }
    }

    /// A person's own switch goes before their roles', one role that is on goes before
    /// those that are off, and no rule is on.
    #[test]
    fn a_persons_switch_goes_before_their_roles() {
        let mut s = Settings::default();
        let rules = json!({
            "hall": {"voice": false}, "crew": {"voice": true, "messaging": false}, "none": {},
        });
        s.role_switches = serde_json::from_value(rules).unwrap();
        s.check().unwrap();
        let voice = |roles: &[&str], own: Option<bool>| {
            let who = Who {
                roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                switches: Switches {
                    voice: own,
                    messaging: None,
                },
                ..user("ann")
            };
            on_for(&s, &who, Feature::Voice)
        };
        assert!(voice(&[], None) && voice(&["none"], None) && voice(&["other"], None));
        assert!(!voice(&["hall"], None) && !voice(&["hall", "none"], None));
        assert!(voice(&["hall", "crew"], None));
        assert!(voice(&["hall"], Some(true)));
        assert!(!voice(&["crew"], Some(false)));
        assert!(!voice(&[], Some(false)));
    }

    /// Voice switched off while people talk: the talk and the call end with their reason,
    /// the places in the channel stay, the clients are told; switched on again both work
    /// on the same sessions.
    #[test]
    fn voice_goes_off_and_on_again_live() {
        let d = idn_common::testing::TempDir::new("voice-switches-live");
        let h = hub(&d);
        let mut c = channel(&h, "Crew");
        let (ann, mut ann_rx) = connect(&h, user("ann"), &[c.id]);
        let (bob, mut bob_rx) = connect(&h, user("bob"), &[c.id]);
        let hello = told(&mut ann_rx).remove(0);
        assert_eq!(
            hello["features"],
            json!({"voice": true, "messaging": true, "data": true})
        );
        assert_eq!(hello["channels"][0]["voice"], true);

        // The channel's: its talk ends, a call goes on.
        let call = h.call(bob, "ann").unwrap();
        h.answer(ann, call, true).unwrap();
        h.talk_start(ann, Target::Channel(c.id), 3).unwrap();
        told(&mut ann_rx);
        c.voice = false;
        h.put_channel(c.clone()).unwrap();
        let got = told(&mut ann_rx);
        let off = got.iter().find(|m| m["t"] == "talking").unwrap();
        assert_eq!(
            (&off["on"], &off["why"]),
            (&json!(false), &json!(VOICE_OFF))
        );
        assert!(!got.iter().any(|m| m["t"] == "features" || m["t"] == "left"));
        let list = got.iter().find(|m| m["t"] == "channels").unwrap();
        let of = &list["channels"][0];
        assert_eq!(
            (&of["voice"], &of["messaging"]),
            (&json!(false), &json!(true))
        );
        let e = h.talk_start(ann, Target::Channel(c.id), 4).unwrap_err();
        assert_eq!(
            e,
            Code::TurnedOff.why("voice is switched off for this channel")
        );
        h.talk_start(ann, Target::Call(call), 5).unwrap();

        // The site's: the call and the talk into it end; texts go on in the channel.
        told(&mut ann_rx);
        told(&mut bob_rx);
        site(&h, false, true);
        let got = told(&mut ann_rx);
        let at = |t: &str| got.iter().position(|m| m["t"] == t).expect(t);
        assert_eq!(got[at("talking")]["why"], VOICE_OFF);
        assert_eq!(got[at("call")]["why"], VOICE_OFF);
        assert_eq!(got[at("features")]["voice"], false);
        assert_eq!(got[at("features")]["messaging"], true);
        assert!(at("talking") < at("features") && at("features") < at("channels"));
        assert_eq!(h.call(ann, "bob").unwrap_err().code, Code::TurnedOff);
        h.message(bob, &Target::Channel(c.id), "still here")
            .unwrap();
        assert!(told(&mut ann_rx).iter().any(|m| m["t"] == "message"));
        assert!(h.feed_channels().is_empty());

        c.voice = true;
        h.put_channel(c.clone()).unwrap();
        site(&h, true, true);
        let got = told(&mut ann_rx);
        assert!(
            got.iter()
                .any(|m| m["t"] == "features" && m["voice"] == true)
        );
        h.talk_start(ann, Target::Channel(c.id), 6).unwrap();
        h.call(ann, "bob").unwrap();
        assert_eq!(h.feed_channels().len(), 1);
    }

    /// An all-call goes on in the channels whose voice is still on, and ends with the last.
    #[test]
    fn an_all_call_leaves_a_channel_switched_off() {
        let d = idn_common::testing::TempDir::new("voice-switches-all");
        let h = hub(&d);
        let (mut a, mut b) = (channel(&h, "A"), channel(&h, "B"));
        let dispatcher = Who {
            admin: true,
            ..user("ann")
        };
        let (ann, _rx) = connect(&h, dispatcher, &[a.id, b.id]);
        h.talk_start(ann, Target::All, 1).unwrap();
        a.voice = false;
        h.put_channel(a.clone()).unwrap();
        let reach = |h: &Hub| {
            let st = h.st.lock_ok();
            st.sessions[&ann].talk.as_ref().map(|t| t.reach.clone())
        };
        assert_eq!(reach(&h), Some([b.id].into()));
        // Started anew, it reaches the one that is on.
        h.talk_start(ann, Target::All, 2).unwrap();
        assert_eq!(reach(&h), Some([b.id].into()));
        b.voice = false;
        h.put_channel(b.clone()).unwrap();
        assert_eq!(reach(&h), None);
        assert!(!went(h.talk_start(ann, Target::All, 3)));
    }

    /// One person's messaging switched off: texts to them are kept and not told, and are in
    /// their history once it is on again. Their switch is kept beside their own settings,
    /// and holds for their next session and over a restart.
    #[test]
    fn a_persons_own_switch_hides_their_texts_and_is_kept() {
        let d = idn_common::testing::TempDir::new("voice-switches-person");
        {
            let h = hub(&d);
            let c = channel(&h, "Crew");
            let to = Target::Channel(c.id);
            let (ann, _ann_rx) = connect(&h, user("ann"), &[c.id]);
            let (bob, mut bob_rx) = connect(&h, user("bob"), &[c.id]);
            told(&mut bob_rx);
            let off = given(json!({"messaging": false}));
            h.set_switches("bob", off, "test").unwrap();
            h.message(ann, &to, "one").unwrap();
            h.message(ann, &Target::User("bob".into()), "two").unwrap();
            let got = told(&mut bob_rx);
            assert_eq!(got[0]["t"], "features");
            assert_eq!(got[0]["messaging"], false);
            assert!(!got.iter().any(|m| m["t"] == "message"), "{got:?}");
            let e = h.message(bob, &to, "no").unwrap_err();
            assert_eq!(e, Code::TurnedOff.why("messaging is switched off for you"));
            // (His own choice, saved since, leaves the switch.)
            h.set_instant_from(bob, InstantFrom::Never).unwrap();
            assert!(!went(h.history(bob, &to)));
            h.set_switches("bob", given(json!({"messaging": null})), "test")
                .unwrap();
            let all = h.history(bob, &to).unwrap();
            assert_eq!(all.last().unwrap().text, "one");
            h.talk_start(bob, to.clone(), 1).unwrap();
            h.set_switches("bob", given(json!({"voice": false})), "test")
                .unwrap();
            assert!(h.st.lock_ok().sessions[&bob].talk.is_none());
            let e = h.call(ann, "bob").unwrap_err();
            assert_eq!(e, Code::TurnedOff.why("voice is switched off for them"));
            let own = h.store.user_settings("bob");
            assert_eq!(own.instant_from, InstantFrom::Never);
            // Someone the site doesn't know; a driver not on shift is kept.
            let e = h.set_switches("eve", off, "test").unwrap_err();
            assert_eq!(e.code, Code::NotFound);
            h.set_switches("driver:7", off, "test").unwrap();
        }
        let h = hub(&d);
        let read = h
            .set_switches("driver:7", SwitchesGiven::default(), "test")
            .unwrap();
        assert_eq!((read.voice, read.messaging), (None, Some(false)));
        let (_bob, mut bob_rx) = connect(&h, user("bob"), &[]);
        let hello = told(&mut bob_rx).remove(0);
        assert_eq!(
            hello["features"],
            json!({"voice": false, "messaging": true, "data": true})
        );
        assert_eq!(hello["settings"], json!({"instant_from": "never"}));
    }

    /// While a person's settings can't be read nothing of them is written over, and they
    /// aren't let in as if nothing were switched off.
    #[test]
    fn settings_that_cannot_be_read_are_not_taken_for_none() {
        let d = idn_common::testing::TempDir::new("voice-switches-unread");
        let h = hub(&d);
        let (bob, _bob_rx) = connect(&h, user("bob"), &[]);
        let off = given(json!({"voice": false}));
        h.set_switches("bob", off, "test").unwrap();
        h.store.damage_user_settings("bob");
        let more = given(json!({"messaging": false}));
        let e = h.set_switches("bob", more, "test").unwrap_err();
        assert_eq!(e.code, Code::Internal);
        let e = h.set_instant_from(bob, InstantFrom::Never).unwrap_err();
        assert_eq!(e.code, Code::Internal);
        assert!(h.store.try_user_settings("bob").is_err(), "left as it was");
        assert!(!h.st.lock_ok().sessions[&bob].features.voice);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let e = h.connect(user("bob"), tx).map(|_| ()).unwrap_err();
        assert_eq!(e.code, Code::Internal);
        // (Someone else's are read.)
        let (ann, _ann_rx) = connect(&h, user("ann"), &[]);
        // Whom he lets talk to him straight away isn't known: nobody for now, not anyone.
        let to_bob = Target::User("bob".into());
        let e = h.talk_start(ann, to_bob, 1).unwrap_err();
        assert_eq!(e.code, Code::Busy);
        // A person given again while theirs can't be read keeps the switches it is on with.
        let put = |name: &str| {
            let p = serde_json::from_value(json!({"id": "K1", "name": name})).unwrap();
            h.person_put(p, false, None, true, "test").unwrap()
        };
        let r = put("Kim");
        h.set_switches("person:K1", given(json!({"voice": false})), "test")
            .unwrap();
        let p = h
            .person_by_credential(r["credential"].as_str().unwrap())
            .unwrap();
        let (kim, _kim_rx) = connect(&h, h.person_who(&p), &[]);
        h.store.damage_user_settings("person:K1");
        put("Kim B");
        let st = h.st.lock_ok();
        assert_eq!(st.sessions[&kim].who.name, "Kim B");
        assert!(!st.sessions[&kim].features.voice);
    }

    /// Switches given with an assignment are its person's own; left out, they stay.
    #[test]
    fn an_assignment_may_carry_switches() {
        let d = idn_common::testing::TempDir::new("voice-switches-assigned");
        let h = hub(&d);
        let put = |v: Value| {
            let p = serde_json::from_value(v).unwrap();
            h.person_put(p, false, None, true, "test").unwrap()
        };
        let r = put(json!({"id": "K1", "name": "Kim", "voice": false}));
        let p = h
            .person_by_credential(r["credential"].as_str().unwrap())
            .unwrap();
        let (kim, mut rx) = connect(&h, h.person_who(&p), &[]);
        let hello = told(&mut rx).remove(0);
        assert_eq!(
            hello["features"],
            json!({"voice": false, "messaging": true, "data": true})
        );
        // Given again under another name, without a word of them.
        put(json!({"id": "K1", "name": "Kim B"}));
        let hello = told(&mut rx).into_iter().find(|m| m["t"] == "hello");
        assert_eq!(hello.unwrap()["features"]["voice"], false);
        put(json!({"id": "K1", "name": "Kim B", "voice": null}));
        assert!(h.st.lock_ok().sessions[&kim].features.voice);
    }

    /// What Voice is started with sets the switches once: changed live, they survive a
    /// restart with the same options, and follow an option that changed.
    #[test]
    fn start_options_leave_a_live_change_alone() {
        let d = idn_common::testing::TempDir::new("voice-switches-start");
        let start = |voice, messaging| {
            let h = hub(&d);
            h.take_start_options(StartOptions { voice, messaging })
                .unwrap();
            h
        };
        let on = |h: &Hub| (h.settings().voice_on, h.settings().messaging_on);
        let h = start(false, Some(true));
        assert_eq!(on(&h), (false, true));
        site(&h, true, true);
        drop(h);
        let h = start(false, Some(true));
        assert_eq!(on(&h), (true, true));
        drop(h);
        let h = start(false, Some(true));
        site(&h, false, false);
        drop(h);
        let h = start(true, Some(true));
        assert_eq!(on(&h), (true, false));
        let none = StartOptions {
            voice: false,
            messaging: None,
        };
        assert_eq!(
            h.take_start_options(none).unwrap_err().code,
            Code::BadRequest
        );
    }
}
