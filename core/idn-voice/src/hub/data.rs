//! App data at the hub (`data.rs`): who may use it, a session's requests to the site's
//! program and their answers, the program's pushes (those kept until acknowledged in
//! `pushes.rs`), and what it is told of sessions and pushes. The program is never called
//! with the hub's state locked.

use super::*;
use crate::data::{
    DataAnswer, DataDelivery, DataFrom, DataHost, DataPushed, DataQueue, DataReply, DataRequest,
    Item, Limits, PushState, SessionEvent, status_ok, topic_ok,
};
use crate::pushes::{DataAcks, Keep};
use std::collections::{HashSet, VecDeque};

/// One thing the program is told.
enum Told {
    Session(SessionEvent, DataFrom),
    Push(DataDelivery),
}

/// The numbers taken of one `data_ack` at most.
const ACKS_EACH: usize = 1024;

/// The program that takes app data, and what it hasn't been told yet.
#[derive(Default)]
pub(super) struct DataSide {
    host: Mutex<Option<Arc<dyn DataHost>>>,
    /// Noted with the state locked, told once it is let go.
    events: Mutex<VecDeque<Told>>,
    /// Held while the events are told, so they are in order. Taken before `events` and
    /// `host`, never with the hub's state locked.
    telling: Mutex<()>,
    /// Messages dropped since the start: too many waited, or a push kept wasn't
    /// acknowledged in time.
    pub(super) dropped: AtomicU64,
}

/// Whose session it is, for app data; none for a guest and a channel's program (and a
/// site user named like a handset's key, who isn't that handset).
fn data_from(id: Sid, who: &Who) -> Option<DataFrom> {
    who.answers_to(who.key()).then(|| DataFrom {
        key: who.key().to_owned(),
        session: id.into(),
        name: who.name.clone(),
    })
}

/// Whether the session has a connection now.
fn connected(s: &Session) -> bool {
    s.away.is_none() && !s.tx.is_closed()
}

impl Hub {
    /// Notes what became of session `id` for the program ([`Hub::tell_data_host`]).
    pub(super) fn data_event(&self, what: SessionEvent, id: Sid, who: &Who) {
        if let Some(from) = data_from(id, who) {
            let mut events = self.data.events.lock_ok();
            events.push_back(Told::Session(what, from));
        }
    }

    /// Notes for the program what became of pushes since last noted, and counts those
    /// lost.
    fn pushes_noted(&self, st: &mut State) {
        let told = st.pushes.take_told();
        if !told.is_empty() {
            let mut events = self.data.events.lock_ok();
            events.extend(told.into_iter().map(Told::Push));
        }
        let lost = st.pushes.take_lost();
        self.data.dropped.fetch_add(lost, Ordering::Relaxed);
    }

    /// Session `id` of `who` is on a new connection whose client acknowledges pushes as
    /// `acks` says; `had`: the stream of them it has. The one it has from now on; none for
    /// a client that doesn't, and for who can't have app data.
    pub(super) fn pushes_opened(
        st: &mut State,
        had: Option<u64>,
        id: Sid,
        who: &Who,
        acks: &DataAcks,
    ) -> Option<u64> {
        let sid = id.into();
        if let Some(p) = had {
            if acks.acks && st.pushes.is_on(p, sid) {
                return had;
            }
            st.pushes.end(p, sid);
        }
        let key = who.key();
        (acks.acks && who.answers_to(key)).then(|| st.pushes.open(key, sid, acks.from.as_deref()))
    }

    /// For session `s`'s new connection: its stream's name into its `hello`, and the pushes
    /// kept there into what waits for it.
    pub(super) fn pushes_again(st: &State, s: &Session, hello: &mut Value) {
        let Some(p) = s.pushes else { return };
        if let Some(t) = st.pushes.token(p) {
            hello["data_from"] = json!(t);
            s.data.resend(st.pushes.left(p));
        }
    }

    /// Session `id` is ended on purpose, by its client or from here: what is kept for its
    /// app goes with it.
    pub(super) fn pushes_over(st: &mut State, id: Sid) {
        if let Some(p) = st.sessions.get(&id).and_then(|s| s.pushes) {
            st.pushes.end(p, id.into());
        }
    }

    /// The pushes past their time go, those still waiting for a connection too.
    pub(super) fn pushes_tick(&self, st: &mut State, now: Instant) {
        let keep = Keep::of(&st.settings);
        for (sid, seqs) in st.pushes.tick(now, &keep) {
            let s = Sid::try_from(sid).ok().and_then(|i| st.sessions.get(&i));
            if let Some(s) = s {
                s.data.forget(&seqs);
            }
        }
        self.pushes_noted(st);
    }

    /// A client's `data_ack`: the pushes numbered in `seq` are with its app. One that
    /// can't be read is passed over (its pushes come once more).
    pub(crate) fn data_acked(&self, sid: Sid, v: &Value) {
        let Some(seqs) = v["seq"].as_array().filter(|a| a.len() <= ACKS_EACH) else {
            return;
        };
        let seqs: Vec<u64> = seqs.iter().filter_map(Value::as_u64).collect();
        let mut st = self.st.lock_ok();
        let Some(p) = st.sessions.get(&sid).and_then(|s| s.pushes) else {
            return;
        };
        st.pushes.acked(p, sid.into(), &seqs);
        self.pushes_noted(&mut st);
        drop(st);
        self.tell_data_host();
    }

    /// The data stream of session `sid`'s connection `conn` closed: the pushes kept wait
    /// once more (its client drops those it had).
    pub(crate) fn data_again(&self, sid: Sid, conn: u64) {
        let st = self.st.lock_ok();
        if let Some(s) = st
            .sessions
            .get(&sid)
            .filter(|s| s.conn == conn && connected(s))
            && let Some(p) = s.pushes.filter(|p| st.pushes.is_on(*p, sid.into()))
        {
            s.data.resend(st.pushes.left(p));
        }
    }

    /// Tells the program what became of sessions and pushes since last told, in order:
    /// after a session is made, resumed or let go, before each request, after each
    /// acknowledgement, and at each tick. Not to
    /// be called with any of the hub's locks held. A panic of the program's ends there.
    pub(crate) fn tell_data_host(&self) {
        let _telling = self.data.telling.lock_ok();
        loop {
            let Some(told) = self.data.events.lock_ok().pop_front() else {
                return;
            };
            let Some(h) = self.data.host.lock_ok().clone() else {
                continue;
            };
            match told {
                Told::Session(what, who) => {
                    self.program_call("app data: session", || h.session(what, who));
                }
                Told::Push(d) => self.program_call("app data: delivered", || h.delivered(d)),
            }
        }
    }

    /// Runs the program's `call`; a panic in it ends there, said in the log once. (It ended
    /// the thread that called: the hub's tick, or a session's before it was let go.)
    fn program_call(&self, call: &'static str, f: impl FnOnce()) {
        // (Not the panic's own words: they may hold what the app sent.)
        let log = |_: &str| {
            crate::log_as(
                self.log_name.as_deref(),
                &format!("voice: the site's program panicked in a call to it ({call})"),
            );
        };
        idn_common::entry::guarded(log, call, (), f);
    }

    /// The app data that waits for session `id` on its connection numbered `conn`; none
    /// once it is on another, or gone.
    pub(crate) fn data_queue(&self, id: Sid, conn: u64) -> Option<Arc<DataQueue>> {
        let st = self.st.lock_ok();
        let s = st.sessions.get(&id).filter(|s| s.conn == conn)?;
        Some(s.data.clone())
    }

    /// A session's `data` message: to the program, or refused. The answer goes to the
    /// session by itself.
    pub(crate) fn data_request(self: &Arc<Self>, sid: Sid, v: &Value) {
        let Some(id) = crate::session::mark(&v["id"]) else {
            let e = Code::BadRequest.why("id: a number, or a text of at most 64 bytes");
            return self.data_refused(sid, None, None, &e);
        };
        if let Err(e) = self.data_ask(sid, &id, v) {
            self.data_refused(sid, None, Some(&id), &e);
        }
    }

    fn data_ask(self: &Arc<Self>, sid: Sid, id: &Value, v: &Value) -> Result<(), Refusal> {
        let (from, limits) = {
            let mut st = self.st.lock_ok();
            let limits = Limits::of(&st.settings);
            limits.need_on()?;
            let s = st.sessions.get_mut(&sid).ok_or_else(gone)?;
            let from = data_from(sid, &s.who)
                .ok_or_else(|| Code::NotSignedIn.why("sign in to use app data"))?;
            if !s.asked.allow(Some(limits.per_min)) {
                let per = limits.per_min;
                return Err(Code::TooMany.why(format!("at most {per} requests a minute")));
            }
            (from, limits)
        };
        let topic = v["topic"].as_str().unwrap_or_default();
        topic_ok(topic)?;
        let payload = v["payload"]
            .as_str()
            .ok_or_else(|| Code::BadRequest.why("payload: a text"))?;
        limits.size(payload)?;
        // (The program has heard of the session before its first request.)
        self.tell_data_host();
        let host = self.data.host.lock_ok().clone();
        let host = host.ok_or_else(|| Code::NotRunning.why("no program is listening"))?;
        let request = DataRequest {
            from,
            id: match id {
                Value::String(s) => s.clone(),
                n => n.to_string(),
            },
            topic: topic.to_owned(),
            payload: payload.to_owned(),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        // (Weak: an answer awaited doesn't keep Voice running.)
        let (hub, id, key) = (Arc::downgrade(self), id.clone(), request.from.key.clone());
        let until = tokio::time::Instant::now() + limits.wait;
        tokio::spawn(async move {
            let answered = async {
                match rx.await {
                    Ok(a) => a,
                    // (Let go unanswered: as one that never comes.)
                    Err(_) => std::future::pending().await,
                }
            };
            let a = tokio::time::timeout_at(until, answered)
                .await
                .unwrap_or_else(|_| {
                    Err(Code::Timeout.why("the site's program didn't answer in time"))
                });
            if let Some(h) = hub.upgrade() {
                h.data_answered(sid, &key, &id, a);
            }
        });
        // (Panicked, its reply is dropped: unanswered.)
        let reply = DataReply::to(move |a| {
            let _ = tx.send(a);
        });
        self.program_call("app data: request", || host.request(request, reply));
        Ok(())
    }

    /// The answer to request `id` of session `sid`, or why there is none: sent where the
    /// session is connected now, while it is still `key`'s; dropped otherwise.
    fn data_answered(&self, sid: Sid, key: &str, id: &Value, a: Result<DataAnswer, Refusal>) {
        let limits = Limits::of(&self.st.lock_ok().settings);
        let sent = a.and_then(|a| {
            limits.need_on()?;
            if !status_ok(&a.status) {
                return Err(Code::Timeout.why("the site's program gave no answer that can be read"));
            }
            let mut m = json!({"t": "data_answer", "id": id, "status": a.status});
            if let Some(p) = a.payload {
                limits.size(&p)?;
                m["payload"] = json!(p);
            }
            let item = Item {
                text: m.to_string().into(),
                piece: limits.piece,
            };
            let taken = self.data_session(sid, Some(key), |s| s.data.answer(item));
            if taken == Some(false) {
                self.data.dropped.fetch_add(1, Ordering::Relaxed);
                return Err(Code::Timeout.why("the answer couldn't be sent: too many wait"));
            }
            Ok(())
        });
        if let Err(e) = sent {
            self.data_refused(sid, Some(key), Some(id), &e);
        }
    }

    /// Tells a session its request `id` was refused: on its data stream while that is open.
    pub(crate) fn data_refused(
        &self,
        sid: Sid,
        key: Option<&str>,
        id: Option<&Value>,
        e: &Refusal,
    ) {
        let mut m = crate::session::err("data", e);
        if let Some(id) = id {
            m["ref"] = id.clone();
        }
        self.data_session(sid, key, |s| {
            if s.data.on_stream() {
                s.data.answer(Item {
                    text: m.to_string().into(),
                    piece: usize::MAX,
                });
            } else {
                send(s, m);
            }
        });
    }

    /// `f` with session `sid`, while it is connected and (given) still `key`'s.
    fn data_session<T>(
        &self,
        sid: Sid,
        key: Option<&str>,
        f: impl FnOnce(&Session) -> T,
    ) -> Option<T> {
        let st = self.st.lock_ok();
        let s = st.sessions.get(&sid)?;
        (connected(s) && key.is_none_or(|k| s.who.key() == k)).then(|| f(s))
    }

    fn data_push(
        &self,
        keys: &[String],
        topic: &str,
        payload: &str,
    ) -> Result<DataPushed, Refusal> {
        let limits = Limits::of(&self.st.lock_ok().settings);
        limits.need_on()?;
        topic_ok(topic)?;
        limits.size(payload)?;
        let m = json!({"t": "data", "topic": topic, "payload": payload});
        let item = Item {
            text: m.to_string().into(),
            piece: limits.piece,
        };
        let keys: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let (mut sent, mut kept, mut lost) = (0, 0, 0);
        let (now, wall) = (Instant::now(), now_ms().unsigned_abs());
        let mut st = self.st.lock_ok();
        let State {
            sessions,
            pushes,
            settings,
            ..
        } = &mut *st;
        let keep = Keep::of(settings);
        let push = pushes.next_push(wall);
        pushes.begin(push, now);
        for (id, s) in sessions.iter() {
            let (sid, key, on) = (u64::from(*id), s.who.key(), connected(s));
            if !keys.contains(key) || !s.who.answers_to(key) {
                continue;
            }
            match s.pushes.filter(|_| !keep.time.is_zero()) {
                // (Its app is on a newer session already: it has it there.)
                Some(p) if !pushes.is_on(p, sid) => continue,
                Some(p) => {
                    let Some((seq, gone)) = pushes.keep(p, push, item.clone(), now, &keep) else {
                        continue;
                    };
                    if !on {
                        kept += 1;
                        continue;
                    }
                    s.data.forget(&gone);
                    s.data.push_numbered(seq, item.clone());
                }
                None if on => {
                    lost += s.data.push(item.clone());
                    pushes.note(push, key, sid, PushState::NoAck, now);
                }
                None => continue,
            }
            sent += 1;
        }
        // Those whose session ended with their link: kept until their app is back.
        for p in pushes.away_of(|k| keys.contains(k), now, &keep) {
            pushes.keep(p, push, item.clone(), now, &keep);
            kept += 1;
        }
        // (Told at the next tick, not from here: this may be within a call to the program.)
        self.pushes_noted(&mut st);
        drop(st);
        self.data.dropped.fetch_add(lost, Ordering::Relaxed);
        Ok(DataPushed {
            sessions: sent,
            push,
            kept,
        })
    }
}

impl crate::Voice {
    /// The program that takes sessions' app data from now on; `None`: nobody listens
    /// (requests are refused, `not_running`). Voice holds it until another is set: one
    /// that holds this Voice itself keeps both alive. It is told of sessions from now on;
    /// those there already: [`Voice::data_sessions`](Self::data_sessions). Not to be
    /// called from within [`DataHost::session`].
    pub fn set_data_host(&self, host: Option<Arc<dyn DataHost>>) {
        // (What happened before is the last one's to hear, not the new one's.)
        self.hub.tell_data_host();
        let old = std::mem::replace(&mut *self.hub.data.host.lock_ok(), host);
        drop(old);
    }

    /// Nobody listens from now on, and the program isn't told what it hasn't heard yet: for
    /// a Voice let go of, which may happen within a call to that program. (As
    /// [`set_data_host`](Self::set_data_host) it waited there for itself.)
    pub fn clear_data_host(&self) {
        let old = self.hub.data.host.lock_ok().take();
        drop(old);
    }

    /// Pushes `payload` under `topic` to every connected session of each of `keys`: how
    /// many sessions it was handed to, and the push's id. A client that acknowledges
    /// pushes has it kept until it does, `data_keep_s` at most, sent again when its app is
    /// back after a lost link; one away now has it kept too ([`DataPushed::kept`]). What
    /// became of it: [`DataHost::delivered`], or [`Voice::data_state`](Self::data_state).
    /// Refused: `turned_off`, `too_large`, `bad_request` (the topic). From any thread; it
    /// waits for no store.
    pub fn send_data(
        &self,
        keys: &[String],
        topic: &str,
        payload: &str,
    ) -> Result<DataPushed, Refusal> {
        self.hub.data_push(keys, topic, payload)
    }

    /// What became of push `push` for each session it was for, those still waiting too;
    /// `None`: no such push, or one longer ago than `data_state_s` (or than the last 4096).
    pub fn data_state(&self, push: u64) -> Option<Vec<DataDelivery>> {
        self.hub.st.lock_ok().pushes.state(push)
    }

    /// The sessions there are now, and whether each is connected (else it waits to
    /// resume): for a program that starts.
    pub fn data_sessions(&self) -> Vec<(DataFrom, bool)> {
        let st = self.hub.st.lock_ok();
        st.sessions
            .iter()
            .filter_map(|(id, s)| Some((data_from(*id, &s.who)?, connected(s))))
            .collect()
    }
}
