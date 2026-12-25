//! A dispatch line (§V.4): a channel whose members are drivers and the dispatchers who
//! cover them. What a driver says there is for dispatch alone; what a dispatcher says is
//! for one driver, or for the whole line. Everything said has its conversation (the driver
//! it is with; none: it is for everyone), worked out in one place ([`conversation`]), and
//! who is told of it, live or later, is decided in one place ([`told`]).

use super::*;
use crate::store::Conversation;
use idn_voice_audio::reason;

/// Whether `who`, a member of `channel`, is told of what was said there in `conversation`
/// (a driver's key; none: said to the whole channel, as everything outside a dispatch line
/// is): the one rule that keeps drivers from each other. The channel's program listener
/// and dispatchers are told everything; anyone else, their own conversation alone. It
/// holds by what was said, not by what the channel is now: a line made an ordinary channel
/// since keeps its old conversations apart.
pub(super) fn told(
    settings: &Settings,
    who: &Who,
    channel: u32,
    conversation: Option<&str>,
) -> bool {
    let Some(key) = conversation else {
        return true;
    };
    is_program_listener(who, channel) || is_dispatch(who, settings) || who.answers_to(key)
}

/// Whether `who`, a member of `channel`, hears what is said there in `conversation`: only
/// if [`told`] of it, and in a talkback channel only its program listener (voice-out of
/// its IDN source) and administrators.
pub(super) fn hears(st: &State, who: &Who, channel: u32, conversation: Option<&str>) -> bool {
    let talkback = st.channels.get(&channel).is_some_and(|c| c.talkback);
    (!talkback || is_program_listener(who, channel) || (who.admin && who.feed.is_none()))
        && told(&st.settings, who, channel, conversation)
}

fn is_program_listener(who: &Who, channel: u32) -> bool {
    who.feed == Some(channel) && who.program == Program::Out
}

/// Whether `channel` is a dispatch line.
pub(super) fn is_line(st: &State, channel: u32) -> bool {
    st.channels.get(&channel).is_some_and(|c| c.dispatch_line)
}

/// The name of the driver `key` while they are in the line `channel` (a session of theirs
/// is, or waits for its resume); a dispatcher is none.
fn driver_in<'a>(st: &'a State, channel: u32, key: &str) -> Option<&'a str> {
    st.sessions
        .values()
        .find(|s| {
            s.channels.contains_key(&channel)
                && s.who.answers_to(key)
                && !is_dispatch(&s.who, &st.settings)
        })
        .map(|s| s.who.name.as_str())
}

/// The conversation of what `who` says in `channel`, to the driver `to` when one is named.
/// Outside a dispatch line none. In one: a driver's is always their own; a dispatcher's
/// the driver's they name, or none (an announcement to the whole line). `Err`: why it
/// can't be said.
pub(super) fn conversation(
    st: &State,
    who: &Who,
    channel: u32,
    to: Option<&str>,
) -> Result<Option<Conversation>, Refusal> {
    if !is_line(st, channel) {
        return match to {
            Some(_) => {
                Err(Code::BadRequest.why("one member of a channel: in a dispatch line only"))
            }
            None => Ok(None),
        };
    }
    if is_dispatch(who, &st.settings) {
        let Some(key) = to else {
            return Ok(None);
        };
        let name = driver_in(st, channel, key)
            .ok_or_else(|| Code::NotFound.why(format!("{key} is not a driver in this line")))?;
        return Ok(Some(Conversation {
            key: key.to_owned(),
            name: name.to_owned(),
        }));
    }
    if to.is_some() {
        return Err(
            Code::NotAllowed.why("talking to one driver in a dispatch line is for dispatch")
        );
    }
    // (A program, a guest, or a site user named like a handset's key: nobody's
    // conversation is theirs, and it is never made another's.)
    if !who.answers_to(who.key()) {
        return Err(
            Code::NotAllowed.why("a dispatch line is for signed-in drivers and dispatchers")
        );
    }
    Ok(Some(Conversation {
        key: who.key().to_owned(),
        name: who.name.clone(),
    }))
}

/// Says in message `m` about `channel` whose conversation it is: `conversation` (the
/// driver's key) and `conversation_name`, null for an announcement; nothing outside a
/// dispatch line (one that has a conversation all the same was one when it was said).
pub(super) fn tag(st: &State, m: &mut Value, channel: u32, conversation: Option<&Conversation>) {
    if conversation.is_some() || is_line(st, channel) {
        m["conversation"] = json!(conversation.map(|c| &c.key));
        m["conversation_name"] = json!(conversation.map(|c| &c.name));
    }
}

impl Hub {
    /// Ends the talks in the line `channel` that no longer are what they were when they
    /// started: the talker got or lost the dispatch permission since, or the driver talked
    /// to is no driver of the line any more.
    pub(super) fn settle_line(&self, st: &mut State, channel: u32) {
        if !is_line(st, channel) {
            return;
        }
        let over: Vec<(Sid, &'static str)> = st
            .sessions
            .iter()
            .filter_map(|(id, s)| {
                let t = s.talk.as_ref().filter(|t| t.is_in(channel))?;
                if is_dispatch(&s.who, &st.settings) != t.dispatch {
                    return Some((*id, reason::talk::ACCESS_CHANGED));
                }
                let c = t.conversation.as_ref()?;
                driver_in(st, channel, &c.key)
                    .is_none()
                    .then_some((*id, reason::talk::DRIVER_LEFT))
            })
            .collect();
        for (id, why) in over {
            self.stop_talk_locked(st, id, why);
        }
    }

    /// Session `id` is another person now, or got or lost the dispatch permission: what
    /// waits for it of conversations it heard as who it was is dropped, talks in its lines
    /// that no longer hold end, and it is told who talks there as it may know now.
    pub(super) fn line_sight_changed(&self, st: &mut State, id: Sid) {
        let Some(s) = st.sessions.get(&id) else {
            return;
        };
        s.frames.forget_private();
        let mine: Vec<u32> = s.channels.keys().copied().collect();
        for c in mine {
            if !is_line(st, c) {
                continue;
            }
            self.settle_line(st, c);
            Self::members_changed(st, c);
            if let Some(s) = st.sessions.get(&id) {
                send(s, Self::talkers_message(st, c, &s.who));
            }
        }
    }

    /// Ends every talk that reaches `channel` (it was made a dispatch line, or is one no
    /// more: a talk's conversation is fixed when it starts).
    pub(super) fn end_talks_in(&self, st: &mut State, channel: u32, why: &str) {
        let ids: Vec<Sid> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.talk.as_ref().is_some_and(|t| t.is_in(channel)))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.stop_talk_locked(st, id, why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};
    use tokio::sync::mpsc::UnboundedReceiver;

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

    /// A member of the line: its session, its sound queue and its messages.
    struct Member {
        id: Sid,
        frames: Arc<FrameQueue>,
        rx: UnboundedReceiver<Out>,
    }

    impl Member {
        /// Whose sound came since last asked, each talker once.
        fn heard(&mut self) -> BTreeSet<Sid> {
            let mut out = BTreeSet::new();
            while let Some(f) = self.frames.take() {
                out.insert(Sid::from_le_bytes(f[1..5].try_into().unwrap()));
            }
            out
        }

        /// The messages of type `t` that came since last asked (others dropped).
        fn told(&mut self, t: &str) -> Vec<Value> {
            let mut out = Vec::new();
            while let Ok(m) = self.rx.try_recv() {
                if let Out::Json(v) = m
                    && v["t"] == t
                {
                    out.push(v);
                }
            }
            out
        }
    }

    /// One dispatch line: the drivers dan and eve, the dispatchers bob and cat, and its
    /// program listener.
    struct Yard {
        h: Arc<Hub>,
        line: u32,
        dan: Member,
        eve: Member,
        bob: Member,
        cat: Member,
        out: Member,
        _dir: idn_common::testing::TempDir,
    }

    fn line_json(id: u32, on: bool) -> Channel {
        serde_json::from_value(json!({
            "id": id, "name": "Dispatch", "kind": "walkie", "half_duplex": true, "limit_s": 0,
            "access": "auth", "allow": [{"role": "driver"}, {"role": "dispatcher"}],
            "record": true, "dispatch_line": on,
        }))
        .unwrap()
    }

    fn join(h: &Arc<Hub>, who: Who, channel: u32) -> Member {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (id, frames) = h.connect(who, tx).unwrap();
        h.join(id, channel, None).unwrap();
        Member { id, frames, rx }
    }

    fn user(name: &str, role: &str) -> Who {
        Who {
            name: name.into(),
            user: true,
            roles: vec![role.into()],
            ..Default::default()
        }
    }

    impl Yard {
        fn new() -> Yard {
            let dir = idn_common::testing::TempDir::new("voice-line");
            let store = Store::open(dir.path(), None).unwrap();
            let h = Hub::new(store, dir.path().to_path_buf(), Arc::new(NoHost), None).unwrap();
            let mut s = h.settings();
            s.dispatch = serde_json::from_value(json!([{"role": "dispatcher"}])).unwrap();
            h.put_settings(s).unwrap();
            let line = h.put_channel(line_json(0, true)).unwrap().id;
            let listener = Who {
                name: "Voice".into(),
                feed: Some(line),
                program: Program::Out,
                ..Default::default()
            };
            Yard {
                dan: join(&h, user("dan", "driver"), line),
                eve: join(&h, user("eve", "driver"), line),
                bob: join(&h, user("bob", "dispatcher"), line),
                cat: join(&h, user("cat", "dispatcher"), line),
                out: join(&h, listener, line),
                line,
                h,
                _dir: dir,
            }
        }

        fn to(&self, driver: &str) -> Target {
            Target::Driver(self.line, driver.into())
        }

        fn all(&self) -> Target {
            Target::Channel(self.line)
        }

        /// A packet from `id`, and who of dan, eve, bob, cat and the listener heard it.
        fn hear(&mut self, id: Sid) -> Vec<&'static str> {
            self.h.media_in(id, &[0xF8, 1]);
            [
                ("dan", &mut self.dan),
                ("eve", &mut self.eve),
                ("bob", &mut self.bob),
                ("cat", &mut self.cat),
                ("out", &mut self.out),
            ]
            .into_iter()
            .filter_map(|(name, m)| m.heard().contains(&id).then_some(name))
            .collect()
        }

        fn talking(&self, id: Sid) -> bool {
            self.h.st.lock_ok().sessions[&id].talk.is_some()
        }

        /// Forgets the messages everyone was sent so far.
        fn quiet(&mut self) {
            for m in [
                &mut self.dan,
                &mut self.eve,
                &mut self.bob,
                &mut self.cat,
                &mut self.out,
            ] {
                m.told("");
            }
        }
    }

    /// Voice stopping ends the talk in progress and has its recording whole and listed when
    /// that returns, though the hub is still held; no other talk starts.
    #[test]
    fn a_stop_finishes_the_recording_in_progress() {
        let y = Yard::new();
        y.h.talk_start(y.dan.id, y.all(), 0).unwrap();
        for _ in 0..50 {
            y.h.media_in(y.dan.id, &[0xF8, 1]);
        }
        y.h.finish_recordings();
        assert!(!y.talking(y.dan.id));
        let got = y.h.store.transmissions_since(0, 10, |_| true).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].frames, 50);
        let file = crate::record::read(&y.h.dir, got[0].id).unwrap();
        assert_eq!(file.len(), 50);
        assert!(y.h.talk_start(y.eve.id, y.all(), 0).is_err());
        y.h.finish_recordings();
    }

    /// A driver is heard by dispatch alone; a dispatcher's answer by that driver and the
    /// other dispatchers; an announcement and a dispatcher's all-call by everyone.
    #[test]
    fn sound_never_goes_from_driver_to_driver() {
        let mut y = Yard::new();
        let (dan, eve, bob) = (y.dan.id, y.eve.id, y.bob.id);
        y.h.talk_start(dan, y.all(), 0).unwrap();
        assert_eq!(y.hear(dan), ["bob", "cat", "out"]);
        // Both drivers at once.
        y.h.talk_start(eve, y.all(), 0).unwrap();
        assert_eq!(y.hear(eve), ["bob", "cat", "out"]);
        assert_eq!(y.hear(dan), ["bob", "cat", "out"]);
        y.h.talk_stop(dan);
        y.h.talk_stop(eve);
        y.h.talk_start(bob, y.to("dan"), 0).unwrap();
        assert_eq!(y.hear(bob), ["dan", "cat", "out"]);
        y.h.talk_start(bob, y.all(), 0).unwrap();
        assert_eq!(y.hear(bob), ["dan", "eve", "cat", "out"]);
        y.h.talk_start(bob, Target::All, 0).unwrap();
        assert_eq!(y.hear(bob), ["dan", "eve", "cat", "out"]);
        // A driver has no all-call, in a line or anywhere.
        assert!(y.h.talk_start(dan, Target::All, 0).is_err());
    }

    /// Only a dispatcher names a driver, only one who is in the line, and only in a line.
    #[test]
    fn one_driver_is_named_by_dispatch_in_a_line_only() {
        let y = Yard::new();
        let start = |id: Sid, t: Target| y.h.talk_start(id, t, 0).unwrap_err().text;
        assert!(start(y.dan.id, y.to("eve")).contains("for dispatch"));
        assert!(start(y.dan.id, y.to("dan")).contains("for dispatch"));
        assert!(start(y.bob.id, y.to("fay")).contains("not a driver"));
        assert!(start(y.bob.id, y.to("cat")).contains("not a driver"));
        let crew =
            y.h.put_channel(Channel {
                id: 0,
                name: "Crew".into(),
                dispatch_line: false,
                ..line_json(0, false)
            })
            .unwrap()
            .id;
        for id in [y.dan.id, y.bob.id] {
            y.h.join(id, crew, None).unwrap();
        }
        let refused = start(y.bob.id, Target::Driver(crew, "dan".into()));
        assert!(refused.contains("dispatch line only"), "{refused}");
        // A site user named like a handset's key can't make its conversation theirs.
        let sly = join(&y.h, user("driver:7", "driver"), y.line);
        assert!(start(sly.id, y.all()).contains("signed-in drivers"));
        assert!(!y.talking(y.dan.id) && !y.talking(y.bob.id) && !y.talking(sly.id));
    }

    /// Half duplex holds in each conversation: a driver waits for a dispatcher in their
    /// own, a dispatcher takes it from the driver, and from another dispatcher unless the
    /// site has them wait. An announcement ends no driver's talk.
    #[test]
    fn each_conversation_has_a_floor_of_its_own() {
        let mut y = Yard::new();
        let (dan, eve, bob, cat) = (y.dan.id, y.eve.id, y.bob.id, y.cat.id);
        y.h.talk_start(bob, y.to("dan"), 0).unwrap();
        y.quiet();
        assert_eq!(y.h.talk_start(dan, y.all(), 0).unwrap_err().text, "busy");
        let busy = y.dan.told("busy");
        assert_eq!(busy[0]["by"], "bob");
        assert_eq!(busy[0]["conversation"], "dan");
        // Eve's conversation is another.
        y.h.talk_start(eve, y.all(), 0).unwrap();
        y.h.talk_stop(bob);
        y.h.talk_start(dan, y.all(), 0).unwrap();
        y.quiet();
        y.h.talk_start(bob, y.to("dan"), 0).unwrap();
        assert!(!y.talking(dan) && y.talking(eve));
        let taken = y.dan.told("taken");
        assert_eq!(taken[0]["by"], "bob");
        assert_eq!(taken[0]["conversation"], "dan");
        // Another dispatcher: takes it, or waits where the site says so.
        y.h.talk_start(cat, y.to("dan"), 0).unwrap();
        assert!(!y.talking(bob) && y.talking(cat));
        let mut s = y.h.settings();
        s.dispatch_waits_for_dispatch = true;
        y.h.put_settings(s).unwrap();
        assert_eq!(
            y.h.talk_start(bob, y.to("dan"), 0).unwrap_err().text,
            "busy"
        );
        // Announcements and all-calls wait for nobody and cut nobody off.
        y.h.talk_start(bob, y.all(), 0).unwrap();
        assert!(y.talking(eve) && y.talking(cat));
        y.quiet();
        y.h.talk_start(bob, Target::All, 0).unwrap();
        assert!(y.talking(eve) && y.talking(cat));
        let on = y.bob.told("talking");
        assert!(on.iter().all(|m| m.get("left_out").is_none()), "{on:?}");
        assert!(y.hear(bob).contains(&"dan"));
        assert!(y.eve.told("taken").is_empty());
    }

    /// A driver is told of the talks in their own conversation and of announcements, and
    /// gets nothing at all when another driver's changes; dispatchers are told all, each
    /// with whose conversation it is.
    #[test]
    fn talkers_are_told_by_conversation() {
        let mut y = Yard::new();
        y.quiet();
        y.h.talk_start(y.dan.id, y.all(), 0).unwrap();
        assert!(y.eve.told("talkers").is_empty());
        let t = &y.dan.told("talkers")[0]["talkers"];
        assert_eq!(t[0]["conversation"], "dan");
        let t = &y.bob.told("talkers")[0]["talkers"];
        assert_eq!(t[0]["name"], "dan");
        assert_eq!(t[0]["conversation"], "dan");
        assert_eq!(t[0]["conversation_name"], "dan");
        y.h.talk_start(y.eve.id, y.all(), 0).unwrap();
        assert!(y.dan.told("talkers").is_empty());
        assert_eq!(
            y.cat.told("talkers").last().unwrap()["talkers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // An announcement: each driver sees it beside their own talk alone.
        y.quiet();
        y.h.talk_start(y.bob.id, y.all(), 0).unwrap();
        for (m, name) in [(&mut y.dan, "dan"), (&mut y.eve, "eve")] {
            let told = m.told("talkers");
            let mut names: Vec<&str> = told[0]["talkers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["bob", name]);
            let bob = told[0]["talkers"].as_array().unwrap();
            let bob = bob.iter().find(|t| t["name"] == "bob").unwrap();
            assert!(bob["conversation"].is_null() && bob.get("conversation").is_some());
        }
        y.h.talk_stop(y.bob.id);
        y.h.talk_stop(y.eve.id);
        // One who joins (another driver) isn't told that dan talks.
        let mut fay = join(&y.h, user("fay", "driver"), y.line);
        for t in fay.told("talkers") {
            assert_eq!(t["talkers"], json!([]));
        }
        // The talker's own `talking` says whose conversation it is, on and off.
        y.quiet();
        y.h.talk_start(y.bob.id, y.to("dan"), 3).unwrap();
        y.h.talk_stop(y.bob.id);
        let talking = y.bob.told("talking");
        assert_eq!(talking.len(), 2);
        assert!(talking.iter().all(|m| m["conversation"] == "dan"));
    }

    /// A driver's member list has the dispatchers and themself; a dispatcher's everyone.
    #[test]
    fn members_are_told_by_the_same_rule() {
        let mut y = Yard::new();
        y.quiet();
        {
            let mut st = y.h.st.lock_ok();
            Hub::members_changed(&mut st, y.line);
            Hub::send_members(&mut st);
        }
        let names = |m: &mut Member| {
            let v = m.told("members").pop().unwrap();
            let mut n: Vec<String> = serde_json::from_value(v["members"].clone()).unwrap();
            assert_eq!(v["who"].as_array().unwrap().len(), n.len());
            n.sort();
            n
        };
        assert_eq!(names(&mut y.dan), ["bob", "cat", "dan"]);
        assert_eq!(names(&mut y.eve), ["bob", "cat", "eve"]);
        assert_eq!(names(&mut y.bob), ["bob", "cat", "dan", "eve"]);
    }

    /// Text messages and their history by the same targets and the same rule.
    #[test]
    fn messages_and_history_stay_in_their_conversation() {
        let mut y = Yard::new();
        y.quiet();
        y.h.message(y.dan.id, &y.all(), "from dan").unwrap();
        y.h.message(y.eve.id, &y.all(), "from eve").unwrap();
        y.h.message(y.bob.id, &y.to("dan"), "to dan").unwrap();
        y.h.message(y.bob.id, &y.all(), "to all").unwrap();
        assert!(y.h.message(y.dan.id, &y.to("eve"), "no").is_err());
        assert!(y.h.message(y.bob.id, &y.to("fay"), "no").is_err());
        let texts = |m: &mut Member| -> Vec<String> {
            m.told("message")
                .iter()
                .map(|m| m["message"]["text"].as_str().unwrap().to_owned())
                .collect()
        };
        let (dans, eves) = (["from dan", "to dan", "to all"], ["from eve", "to all"]);
        let all = ["from dan", "from eve", "to dan", "to all"];
        assert_eq!(texts(&mut y.dan), dans);
        assert_eq!(texts(&mut y.eve), eves);
        assert_eq!(texts(&mut y.cat), all);
        let history = |id: Sid, t: &Target| -> Vec<String> {
            let h = y.h.history(id, t).unwrap();
            h.into_iter().map(|m| m.text).collect()
        };
        assert_eq!(history(y.dan.id, &y.all()), dans);
        assert_eq!(history(y.eve.id, &y.all()), eves);
        assert_eq!(history(y.bob.id, &y.all()), all);
        // One conversation, for dispatch.
        assert_eq!(history(y.bob.id, &y.to("dan")), ["from dan", "to dan"]);
        assert!(y.h.history(y.dan.id, &y.to("eve")).is_err());
        assert!(y.h.history(y.dan.id, &y.to("dan")).is_err());
        // A program's message is an announcement.
        y.h.post(y.line, "Site", "gate shut").unwrap();
        assert_eq!(texts(&mut y.eve), ["gate shut"]);
    }

    /// Recordings: each talk once, with its conversation; a driver is told of and may
    /// replay those of their own and announcements only.
    #[test]
    fn recordings_are_heard_by_the_same_rule() {
        let y = Yard::new();
        for (id, to) in [
            (y.dan.id, y.all()),
            (y.eve.id, y.all()),
            (y.bob.id, y.to("dan")),
            (y.bob.id, y.all()),
        ] {
            y.h.talk_start(id, to, 0).unwrap();
            y.h.media_in(id, &[0xF8, 1]);
            y.h.talk_stop(id);
        }
        let missed = |id: Sid| -> Vec<(String, Option<String>)> {
            let list = y.h.missed(id, 0);
            list.into_iter().map(|t| (t.from, t.conversation)).collect()
        };
        let of = |from: &str, c: Option<&str>| (from.to_owned(), c.map(str::to_owned));
        assert_eq!(
            missed(y.cat.id),
            [
                of("dan", Some("dan")),
                of("eve", Some("eve")),
                of("bob", Some("dan")),
                of("bob", None)
            ]
        );
        assert_eq!(missed(y.dan.id), [of("bob", Some("dan")), of("bob", None)]);
        assert_eq!(missed(y.eve.id), [of("bob", None)]);
        let all = y.h.missed(y.cat.id, 0);
        let may = |id: Sid| -> Vec<bool> { all.iter().map(|t| y.h.may_hear(id, t)).collect() };
        assert_eq!(may(y.dan.id), [true, false, true, true]);
        assert_eq!(may(y.eve.id), [false, true, false, true]);
        assert_eq!(may(y.bob.id), [true; 4]);
        // The line made an ordinary channel since: what was said in it stays apart.
        y.h.put_channel(line_json(y.line, false)).unwrap();
        assert_eq!(missed(y.eve.id), [of("bob", None)]);
        assert_eq!(may(y.eve.id), [false, true, false, true]);
    }

    /// A recording in the store and on disk: two packets, the second `gap_ms` after the
    /// first.
    fn recorded(h: &Hub, gap_ms: u32, t: Transmission) -> u64 {
        let id = h.store.next_transmission().unwrap();
        let mut file = Vec::new();
        for ms in [0, gap_ms] {
            file.extend_from_slice(&ms.to_le_bytes());
            file.extend_from_slice(&2u16.to_le_bytes());
            file.extend_from_slice(&[0xF8, 1]);
        }
        let path = crate::record::path(&h.dir, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, file).unwrap();
        let t = Transmission {
            id,
            start_ms: now_ms(),
            end_ms: now_ms(),
            frames: 2,
            ..t
        };
        h.store.put_transmission(&t).unwrap();
        id
    }

    /// The replay's next frame (true) or its end (false).
    async fn replayed(rx: &mut UnboundedReceiver<Out>) -> bool {
        let next = async {
            loop {
                match rx.recv().await.expect("the session goes on") {
                    Out::Frame(_) => return true,
                    Out::Json(v) if v["t"] == "replay_end" => return false,
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), next)
            .await
            .expect("the replay goes on or ends")
    }

    /// A replay stops when its session may no longer hear the recording (the dispatch
    /// permission lost, the channel left, a line's or an ordinary one), and when the
    /// session is another person's, even one who may hear it too. Others' go on.
    #[tokio::test]
    async fn a_replay_stops_when_who_hears_it_changes() {
        let mut y = Yard::new();
        let crew =
            y.h.put_channel(Channel {
                name: "Crew".into(),
                ..line_json(0, false)
            })
            .unwrap()
            .id;
        for id in [y.dan.id, y.cat.id] {
            y.h.join(id, crew, None).unwrap();
        }
        let truck: Handset = serde_json::from_value(
            json!({"id": "t1", "name": "Truck 1", "created_ms": 1, "secret_sha256": "aa"}),
        )
        .unwrap();
        y.h.hs.lock_ok().insert("t1".into(), truck);
        let drive = |id: &str| {
            let driver = json!({"id": id, "name": id, "roles": ["driver"]});
            let driver = serde_json::from_value(driver).unwrap();
            y.h.assign_driver("t1", Some(driver), "test").unwrap();
        };
        drive("D1");
        let record = y.h.hs.lock_ok()["t1"].clone();
        let mut truck = join(&y.h, y.h.handset_who(&record), crew);
        let private = recorded(
            &y.h,
            2000,
            Transmission {
                channel: Some(y.line),
                from: "eve".into(),
                conversation: Some("eve".into()),
                ..Default::default()
            },
        );
        let open = recorded(
            &y.h,
            2000,
            Transmission {
                channel: Some(crew),
                from: "eve".into(),
                ..Default::default()
            },
        );
        y.h.replay(y.bob.id, private).unwrap();
        for id in [y.cat.id, y.dan.id, truck.id] {
            y.h.replay(id, open).unwrap();
        }
        for m in [&mut y.bob, &mut y.cat, &mut y.dan, &mut truck] {
            assert!(replayed(&mut m.rx).await);
        }
        let mut s = y.h.settings();
        s.dispatch.clear();
        y.h.put_settings(s).unwrap();
        y.h.leave(y.cat.id, crew);
        drive("D2");
        let who = y.h.who(truck.id).unwrap();
        assert_eq!(who.key(), "driver:D2");
        let t = y.h.store.transmission(open).unwrap().unwrap();
        assert!(y.h.may_hear(truck.id, &t));
        for m in [&mut y.bob, &mut y.cat, &mut truck] {
            assert!(!replayed(&mut m.rx).await);
        }
        assert!(replayed(&mut y.dan.rx).await);
        assert!(!replayed(&mut y.dan.rx).await);
    }

    /// What came of a replay since last asked: `frame`, `replay_end`, and `bye`.
    fn of_replay(rx: &mut UnboundedReceiver<Out>) -> Vec<&'static str> {
        let mut out = Vec::new();
        while let Ok(m) = rx.try_recv() {
            match m {
                Out::Frame(_) => out.push("frame"),
                Out::Json(v) if v["t"] == "replay_end" => out.push("replay_end"),
                Out::Close(_) => out.push("bye"),
                _ => {}
            }
        }
        out
    }

    /// A replay whose session ends, is closed or goes on on another connection is told its
    /// end once, where the session's client still is; nothing of it comes after.
    #[tokio::test]
    async fn a_replay_ends_once_with_its_session_or_connection() {
        let mut y = Yard::new();
        let truck: Handset = serde_json::from_value(
            json!({"id": "t1", "name": "Truck 1", "created_ms": 1, "secret_sha256": "aa"}),
        )
        .unwrap();
        y.h.hs.lock_ok().insert("t1".into(), truck.clone());
        let who = y.h.handset_who(&truck);
        let tag = who.handset.clone().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (truck, _frames) = y.h.connect(who, tx).unwrap();
        let hello = |rx: &mut UnboundedReceiver<Out>| -> String {
            match rx.try_recv() {
                Ok(Out::Json(v)) if v["t"] == "hello" => v["resume"].as_str().unwrap().into(),
                _ => panic!("no hello first"),
            }
        };
        let token = hello(&mut rx);
        // One recording to the handset and to the two dispatchers.
        let tid = recorded(
            &y.h,
            500,
            Transmission {
                from: "eve".into(),
                to: vec!["handset:t1".into(), "bob".into(), "cat".into()],
                ..Default::default()
            },
        );
        let past = || tokio::time::sleep(Duration::from_millis(900));
        // Resumed on another connection while it plays: told there, not on the one left.
        y.h.replay(truck, tid).unwrap();
        assert!(replayed(&mut rx).await);
        let (tx, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        y.h.handset_resume(&tag, &token, tx, None).unwrap();
        let token = hello(&mut rx2);
        assert_eq!(of_replay(&mut rx2), ["replay_end"]);
        assert_eq!(of_replay(&mut rx), ["bye"]);
        // At once another: the one before has no part in it.
        y.h.replay(truck, tid).unwrap();
        past().await;
        assert_eq!(of_replay(&mut rx2), ["frame", "frame", "replay_end"]);
        assert!(of_replay(&mut rx).is_empty());
        // Its link lost: told at its resume, though the recording's time is over by then.
        y.h.replay(truck, tid).unwrap();
        assert!(replayed(&mut rx2).await);
        drop(rx2);
        y.h.detach(truck, 1, false);
        past().await;
        let (tx, mut rx3) = tokio::sync::mpsc::unbounded_channel();
        y.h.handset_resume(&tag, &token, tx, None).unwrap();
        hello(&mut rx3);
        assert_eq!(of_replay(&mut rx3), ["replay_end"]);
        // Ended by the server: before the `bye`.
        y.h.replay(truck, tid).unwrap();
        assert!(replayed(&mut rx3).await);
        y.h.handset_end("t1", "test");
        assert_eq!(of_replay(&mut rx3), ["replay_end", "bye"]);
        // The session gone, and its connection about to be closed.
        y.h.replay(y.bob.id, tid).unwrap();
        y.h.replay(y.cat.id, tid).unwrap();
        for m in [&mut y.bob, &mut y.cat] {
            assert!(replayed(&mut m.rx).await);
        }
        y.h.disconnect(y.bob.id);
        y.h.end_replay(y.cat.id, 0);
        for m in [&mut y.bob, &mut y.cat] {
            assert_eq!(of_replay(&mut m.rx), ["replay_end"]);
        }
        past().await;
        for rx in [&mut rx3, &mut y.bob.rx, &mut y.cat.rx] {
            assert!(of_replay(rx).is_empty());
        }
        assert!(y.h.st.lock_ok().replaying.is_empty());
    }

    /// A site user named like a handset's key has none of that handset's recordings and
    /// direct messages; the handset has.
    #[test]
    fn a_name_like_a_handsets_key_is_not_the_handset() {
        let y = Yard::new();
        let connect = |who: Who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (y.h.connect(who, tx).unwrap().0, rx)
        };
        let (sly, _sly_rx) = connect(user("driver:7", "driver"));
        let (truck, _truck_rx) = connect(Who {
            ident: Some("driver:7".into()),
            ..user("Dee", "driver")
        });
        // (Its handset, without a record to connect by.)
        if let Some(s) = y.h.st.lock_ok().sessions.get_mut(&truck) {
            s.who.handset = Some(HandsetTag::default());
        }
        let direct = |from: &str, from_id: Option<&str>, to: &str| {
            let t = Transmission {
                from: from.into(),
                from_id: from_id.map(str::to_owned),
                to: vec![to.into()],
                ..Default::default()
            };
            let id = recorded(&y.h, 0, t);
            y.h.store.transmission(id).unwrap().unwrap()
        };
        let to_truck = direct("bob", None, "driver:7");
        let from_truck = direct("Dee", Some("driver:7"), "bob");
        for t in [&to_truck, &from_truck] {
            assert!(!y.h.may_hear(sly, t));
            assert!(y.h.may_hear(truck, t));
            assert!(y.h.may_hear(y.bob.id, t));
        }
        assert!(y.h.missed(sly, 0).is_empty());
        let missed = y.h.missed(truck, 0);
        assert_eq!(missed.len(), 1);
        assert_eq!(missed[0].id, to_truck.id);
        let conv = store::direct("bob", "driver:7");
        y.h.store
            .add_message(&conv, "bob", "gate 2", now_ms())
            .unwrap();
        let bob = Target::User("bob".into());
        assert!(y.h.history(sly, &bob).is_err());
        assert_eq!(y.h.history(truck, &bob).unwrap().len(), 1);
    }

    /// A dispatcher's talk to a driver who leaves ends; so does anyone's whose dispatch
    /// permission changes, whose sound still waiting of others' conversations is dropped;
    /// and every talk in a channel made a line, or one no more.
    #[test]
    fn talks_end_when_the_line_changes_under_them() {
        let mut y = Yard::new();
        let (dan, eve, bob) = (y.dan.id, y.eve.id, y.bob.id);
        y.h.talk_start(bob, y.to("dan"), 0).unwrap();
        y.quiet();
        y.h.leave(eve, y.line);
        assert!(y.talking(bob));
        y.h.leave(dan, y.line);
        assert!(!y.talking(bob));
        assert_eq!(y.bob.told("talking")[0]["why"], reason::talk::DRIVER_LEFT);
        for id in [dan, eve] {
            y.h.join(id, y.line, None).unwrap();
        }
        // A dispatcher who leaves: their own talk ends, nobody else's.
        y.h.talk_start(eve, y.all(), 0).unwrap();
        y.h.talk_start(bob, y.to("dan"), 0).unwrap();
        y.h.leave(bob, y.line);
        assert!(!y.talking(bob) && y.talking(eve));
        y.h.join(bob, y.line, None).unwrap();
        // No dispatcher any more: bob's announcement ends, and eve's sound that waits for
        // him is not his to hear.
        y.h.talk_start(bob, y.all(), 0).unwrap();
        y.h.media_in(eve, &[0xF8, 1]);
        assert_eq!(y.bob.frames.pending(), 1);
        y.quiet();
        let mut s = y.h.settings();
        let dispatch = std::mem::take(&mut s.dispatch);
        y.h.put_settings(s.clone()).unwrap();
        assert!(!y.talking(bob) && y.talking(eve));
        assert_eq!(y.bob.frames.pending(), 0);
        let told = y.bob.told("talkers");
        assert_eq!(told.last().unwrap()["talkers"], json!([]));
        assert!(y.hear(eve).iter().all(|n| *n == "out"));
        s.dispatch = dispatch;
        y.h.put_settings(s).unwrap();
        // An ordinary channel from now on: nobody goes on under the other rule.
        y.h.put_channel(line_json(y.line, false)).unwrap();
        assert!(!y.talking(eve));
        y.h.talk_start(dan, y.all(), 0).unwrap();
        assert!(y.hear(dan).contains(&"eve"));
        y.h.put_channel(line_json(y.line, true)).unwrap();
        assert!(!y.talking(dan));
        assert!(y.h.st.lock_ok().floor.is_empty());
    }
}
