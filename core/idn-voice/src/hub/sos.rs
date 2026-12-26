//! The SOS button (§V.13.7): an alert from a handset, or from a person the site's program
//! signed in, sent to dispatch until it is acknowledged.

use super::{Hub, Sid, State, Who, gone, is_dispatch, now_ms, send};
use crate::store::{SosFrom, SosRecord};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// An SOS alert not yet acknowledged.
pub(crate) struct Alert {
    id: u64,
    /// Its number in the store's SOS log, which keeps it after it is acknowledged.
    log: u64,
    /// The handset or the person it came from.
    raised: SosFrom,
    from: String,
    /// Who pressed it, for good (`driver:…`, `handset:…` or `person:…`).
    from_id: Option<String>,
    first_ms: i64,
    time_ms: i64,
    position: Option<Value>,
    text: String,
    count: u32,
    /// The last press (merged within `sos_merge_s`).
    last: Instant,
    /// When dispatch was last sent it (`sos_realert_s`).
    sent: Instant,
    /// Whether dispatch was told of it: not yet, for one past `sos_per_min`.
    told: bool,
    /// When it was last written down, and whether it changed since.
    written: Instant,
    unwritten: bool,
}

/// An alert pressed again and again is written down this often at most.
const WRITE_EVERY: Duration = Duration::from_secs(1);

impl Alert {
    /// An alert still open as the store's log kept it, open again after a restart.
    pub(super) fn from_record(r: &SosRecord, now_ms: i64) -> Alert {
        let now = Instant::now();
        let quiet = Duration::from_millis((now_ms - r.time_ms).max(0) as u64);
        Alert {
            id: r.alert,
            log: r.key,
            raised: r.raised.clone(),
            from: r.from.clone(),
            from_id: r.from_id.clone(),
            first_ms: r.first_ms,
            time_ms: r.time_ms,
            position: r.position.clone(),
            text: r.text.clone(),
            count: r.count,
            last: now.checked_sub(quiet).unwrap_or(now),
            sent: now,
            told: true,
            written: now,
            unwritten: false,
        }
    }

    /// The alert, changed, to be written down now; none too soon after the last time, or
    /// not told yet (the tick writes it then).
    fn write_due(&mut self) -> Option<SosRecord> {
        self.unwritten = self.written.elapsed() < WRITE_EVERY;
        if self.unwritten {
            return None;
        }
        self.written = Instant::now();
        Some(self.record(None))
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn renumber(&mut self, id: u64) {
        self.id = id;
    }

    /// Its `handset` `{id, name}` or its `person` `{id, name, key}`, the other null.
    pub fn json(&self) -> Value {
        let (handset, person) = raised_json(&self.raised);
        let driver = match &self.raised {
            SosFrom::Handset { driver, .. } => driver.as_deref(),
            SosFrom::Person { .. } => None,
        };
        json!({
            "id": self.id,
            "handset": handset,
            "person": person,
            "from": self.from,
            "driver": driver,
            "first_ms": self.first_ms,
            "time_ms": self.time_ms,
            "position": self.position,
            "text": self.text,
            "count": self.count,
        })
    }

    /// Whether it came from the handset or person `who` is.
    fn is_of(&self, who: &Who) -> bool {
        raised_by(who).is_some_and(|r| self.raised.is_same(&r))
    }

    /// As the store's SOS log keeps it, acknowledged (`ack`: when, by whom) or not.
    pub(super) fn record(&self, ack: Option<(i64, &str)>) -> SosRecord {
        SosRecord {
            key: self.log,
            alert: self.id,
            raised: self.raised.clone(),
            from: self.from.clone(),
            from_id: self.from_id.clone(),
            first_ms: self.first_ms,
            time_ms: self.time_ms,
            count: self.count,
            position: self.position.clone(),
            text: self.text.clone(),
            ack_ms: ack.map(|(ms, _)| ms),
            by: ack.map(|(_, by)| by.to_owned()),
        }
    }
}

/// What `who` raises an SOS as: its handset, or the person the site's program signed in;
/// `None` for anyone else (a site user, a guest, a program).
fn raised_by(who: &Who) -> Option<SosFrom> {
    if let Some(h) = &who.handset {
        return Some(SosFrom::Handset {
            handset_id: h.id.clone(),
            handset: h.name.clone(),
            driver: h.driver.clone(),
        });
    }
    who.person.as_ref().map(|p| SosFrom::Person {
        person_id: p.id.clone(),
        person: who.name.clone(),
    })
}

/// Whose alerts are counted together: a handset's, or a person's (whatever connection they
/// come by).
fn key_of(r: &SosFrom) -> String {
    match r {
        SosFrom::Handset { handset_id, .. } => format!("handset:{handset_id}"),
        SosFrom::Person { person_id, .. } => format!("person:{person_id}"),
    }
}

/// An alert's `handset` and `person`, as told: one of them null.
fn raised_json(r: &SosFrom) -> (Value, Value) {
    match r {
        SosFrom::Handset {
            handset_id,
            handset,
            ..
        } => (json!({"id": handset_id, "name": handset}), Value::Null),
        SosFrom::Person { person_id, person } => (
            Value::Null,
            json!({"id": person_id, "name": person, "key": format!("person:{person_id}")}),
        ),
    }
}

impl Hub {
    /// An SOS from a handset (its radio's button) or a person: to every session with the
    /// dispatch permission (and those that connect later) until it is acknowledged, the
    /// audit, the log and MQTT `events`. Presses within the site's `sos_merge_s` of the last are the
    /// same alert; later ones, still unacknowledged, send it again (`count`). Dispatch is
    /// told `sos_per_min` times a minute of one handset or person at most, none refused:
    /// a press past it is in its open alert, or in one told once the minute has room. Its
    /// number.
    /// Voice and messaging switched off don't touch it, nor its text: an alarm has no
    /// switch.
    pub fn sos(&self, sid: Sid, position: Option<Value>, text: &str) -> Result<u64, Refusal> {
        let position = match position {
            None => None,
            Some(p) => match (p["lat"].as_f64(), p["lon"].as_f64()) {
                (Some(lat), Some(lon))
                    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
                {
                    Some(json!({"lat": lat, "lon": lon}))
                }
                _ => return Err(Code::BadRequest.why("position: {\"lat\", \"lon\"} in degrees")),
            },
        };
        let text: String = text
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(500)
            .collect();
        let mut st = self.st.lock_ok();
        let Some(s) = st.sessions.get(&sid) else {
            return Err(gone());
        };
        let Some(raised) = raised_by(&s.who) else {
            return Err(
                Code::NotAllowed.why("SOS is for handsets and people the site's program signs in")
            );
        };
        let from = s.who.name.clone();
        let from_id = s.who.ident.clone();
        let now = now_ms();
        let state = &mut *st;
        let merge = Duration::from_secs(state.settings.sos_merge_s as u64);
        let limit = Some(state.settings.sos_per_min as usize);
        let tellings = state.sos_told.entry(key_of(&raised)).or_default();
        let open = state
            .alerts
            .values_mut()
            .find(|a| a.raised.is_same(&raised));
        let id = if let Some(a) = open {
            let quiet = a.last.elapsed() < merge;
            a.last = Instant::now();
            if position.is_some() {
                a.position = position;
            }
            if !text.is_empty() {
                a.text = text;
            }
            // Each press counts and moves the latest time (§V.13.7: first and latest);
            // one merged into the last within `sos_merge_s` doesn't alert dispatch again,
            // nor does one past `sos_per_min`.
            a.count = a.count.saturating_add(1);
            a.time_ms = now;
            if quiet || !a.told || !tellings.allow(limit) {
                let (id, rec) = (a.id, a.write_due());
                drop(st);
                if let Some(rec) = rec {
                    self.store.put_sos(&rec);
                }
                return Ok(id);
            }
            a.raised = raised;
            a.from = from;
            a.from_id = from_id;
            a.id
        } else {
            let id = state.next_alert;
            state.next_alert += 1;
            // (Past `sos_per_min` the alert is there, and told by the tick as soon as the
            // minute has room: pressed and acknowledged in a loop, each round told every
            // dispatcher, and a real one was lost among them.)
            let told = tellings.allow(limit);
            state.alerts.insert(
                id,
                Alert {
                    id,
                    log: self.store.next_sos(),
                    raised,
                    from,
                    from_id,
                    first_ms: now,
                    time_ms: now,
                    position,
                    text,
                    count: 1,
                    last: Instant::now(),
                    sent: Instant::now(),
                    told,
                    written: Instant::now(),
                    unwritten: true,
                },
            );
            if !told {
                // Written at once all the same: held back from dispatch for a minute, it
                // is on disk if the hub stops meanwhile.
                let rec = state.alerts.get_mut(&id).map(|a| {
                    a.unwritten = false;
                    a.record(None)
                });
                drop(st);
                if let Some(rec) = rec {
                    self.store.put_sos(&rec);
                }
                return Ok(id);
            }
            id
        };
        let told = self.tell_sos_locked(&mut st, id);
        drop(st);
        if let Some((rec, a)) = told {
            self.note_sos(&rec, a);
        }
        Ok(id)
    }

    /// Alert `id` to every dispatcher and MQTT `events` now; what is to be written of it
    /// ([`Self::note_sos`]).
    fn tell_sos_locked(&self, st: &mut State, id: u64) -> Option<(SosRecord, Value)> {
        let a = st.alerts.get_mut(&id)?;
        a.told = true;
        a.sent = Instant::now();
        a.written = Instant::now();
        a.unwritten = false;
        let (rec, a) = (a.record(None), a.json());
        for s in st
            .sessions
            .values()
            .filter(|s| is_dispatch(&s.who, &st.settings))
        {
            send(s, json!({"t": "sos", "sos": a}));
        }
        // (Queued before the lock is let go: an acknowledgement's event never comes first,
        // which left the alarm on at whoever follows the events.)
        let mut ev = a.clone();
        ev["event"] = json!("sos");
        self.host.publish("events", &ev, false);
        Some((rec, a))
    }

    /// An alert just told, into the store, the audit and the log.
    fn note_sos(&self, rec: &SosRecord, a: Value) {
        self.store.put_sos(rec);
        self.host.audit(&rec.from, "voice.sos", a);
        let on = match &rec.raised {
            SosFrom::Handset { handset, .. } => format!("handset {handset}"),
            SosFrom::Person { person_id, .. } => format!("person {person_id}"),
        };
        crate::log_as(
            self.log_name.as_deref(),
            &format!("voice: SOS from {} ({on}), alert {}", rec.from, rec.alert),
        );
    }

    /// Alerts held back past `sos_per_min` told once their minute has room, and presses
    /// merged since an alert was last written written down. From the tick.
    pub(super) fn sos_follow_locked(&self, st: &mut State) {
        let limit = Some(st.settings.sos_per_min as usize);
        let mut due = Vec::new();
        for a in st.alerts.values_mut() {
            if a.unwritten
                && let Some(rec) = a.write_due()
            {
                self.store.put_sos(&rec);
            }
            if !a.told
                && st
                    .sos_told
                    .entry(key_of(&a.raised))
                    .or_default()
                    .allow(limit)
            {
                due.push(a.id);
            }
        }
        for id in due {
            if let Some((rec, a)) = self.tell_sos_locked(st, id) {
                self.note_sos(&rec, a);
            }
        }
        st.sos_told.retain(|_, w| !w.is_idle());
    }

    /// Every alert as it is now written down (Voice stops): one held back too, open again
    /// at the next start.
    pub(super) fn write_sos_locked(&self, st: &mut State) {
        for a in st.alerts.values_mut().filter(|a| a.unwritten) {
            a.unwritten = false;
            self.store.put_sos(&a.record(None));
        }
    }

    /// SOS alert `id` acknowledged by `by` (a dispatcher's session `from`, else the API):
    /// taken off every dispatcher's list, the handset or person told, audited. A person
    /// may clear their own alert the same way, dispatch or not; a handset can't.
    pub fn sos_ack(&self, id: u64, by: &str, from: Option<Sid>) -> Result<(), Refusal> {
        let mut st = self.st.lock_ok();
        if let Some(sid) = from {
            let ok = st.sessions.get(&sid).is_some_and(|s| {
                is_dispatch(&s.who, &st.settings)
                    || (s.who.person.is_some()
                        && st.alerts.get(&id).is_some_and(|a| a.is_of(&s.who)))
            });
            if !ok {
                return Err(Code::NotAllowed.why("acknowledging an SOS is for dispatch"));
            }
        }
        let a = st
            .alerts
            .remove(&id)
            .ok_or_else(|| Code::NotFound.why("no such SOS (acknowledged already?)"))?;
        let now = now_ms();
        let m = json!({"t": "sos_ack", "id": id, "by": by, "time_ms": now});
        // (Cleared by the one who pressed it before dispatch was told: nobody else is.)
        let own = from
            .and_then(|sid| st.sessions.get(&sid))
            .is_some_and(|s| a.is_of(&s.who));
        let unheard = own && !a.told;
        for s in st
            .sessions
            .values()
            .filter(|s| (is_dispatch(&s.who, &st.settings) && !unheard) || a.is_of(&s.who))
        {
            send(s, m.clone());
        }
        if unheard {
            return Ok(());
        }
        let (handset, person) = raised_json(&a.raised);
        let detail = json!({
            "id": id, "handset": handset, "person": person, "from": a.from,
            "by": by, "time_ms": now,
        });
        let mut ev = detail.clone();
        ev["event"] = json!("sos_ack");
        self.host.publish("events", &ev, false);
        drop(st);
        self.store.put_sos(&a.record(Some((now, by))));
        self.host.audit(by, "voice.sos.ack", detail);
        Ok(())
    }

    /// Each SOS not acknowledged for the site's `sos_realert_s` (0: never) sent to
    /// dispatch again (`"realert": true`; MQTT `sos_realert`). From the tick.
    pub(super) fn sos_realert_locked(&self, st: &mut State) {
        let every = st.settings.sos_realert_s;
        if every == 0 {
            return;
        }
        let every = Duration::from_secs(every as u64);
        let due: Vec<Value> = st
            .alerts
            .values_mut()
            .filter(|a| a.told && a.sent.elapsed() >= every)
            .map(|a| {
                a.sent = Instant::now();
                a.json()
            })
            .collect();
        for a in due {
            for s in st
                .sessions
                .values()
                .filter(|s| is_dispatch(&s.who, &st.settings))
            {
                send(s, json!({"t": "sos", "sos": a, "realert": true}));
            }
            let mut ev = a;
            ev["event"] = json!("sos_realert");
            self.host.publish("events", &ev, false);
        }
    }

    /// The SOS alerts not yet acknowledged.
    pub fn sos_list(&self) -> Vec<Value> {
        self.st.lock_ok().alerts.values().map(Alert::json).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::Out;
    use crate::store::Store;
    use crate::{Host, LoginRefused, User};
    use std::sync::{Arc, Mutex};

    fn ann() -> User {
        User::with_role("ann", "admin", true)
    }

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
            vec![ann()]
        }
        fn audit(&self, _: &str, _: &str, _: Value) {}
        fn publish(&self, topic: &str, body: &Value, _: bool) {
            if topic == "events" {
                self.0.lock_ok().push(body.clone());
            }
        }
    }

    type Told = tokio::sync::mpsc::UnboundedReceiver<Out>;
    /// A session and what it is told.
    type Signed = (Sid, Told);

    /// A hub that merges no presses, a handset on it and a dispatcher.
    fn hub(d: &std::path::Path) -> (Arc<Hub>, Arc<Events>, Signed, Signed) {
        let events = Arc::new(Events::default());
        let store = Store::open(d, None).unwrap();
        let h = Hub::new(store, d.to_path_buf(), events.clone(), None).unwrap();
        h.st.lock_ok().settings.sos_merge_s = 0;
        h.st.lock_ok().settings.sos_per_min = 10_000;
        h.handset_add("Truck 1").unwrap();
        let (truck, _) = h.handset_issue("Truck 1").unwrap();
        let connect = |who: Who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            (h.connect(who, tx).unwrap().0, rx)
        };
        let truck = connect(h.handset_who(&truck));
        let ann = connect(crate::http::who_of(&ann()));
        (h, events, truck, ann)
    }

    /// The alerts told since the last look: each one's count, and whether it was sent again
    /// by itself.
    fn alerts(rx: &mut Told) -> Vec<(u64, bool)> {
        let mut out = Vec::new();
        while let Ok(o) = rx.try_recv() {
            if let Out::Json(v) = o
                && v["t"] == "sos"
            {
                let count = v["sos"]["count"].as_u64().unwrap();
                out.push((count, v["realert"] == true));
            }
        }
        out
    }

    /// An SOS nobody acknowledges is sent to dispatch again every `sos_realert_s`, and at
    /// each press past `sos_merge_s`; not once it is acknowledged, nor with 0.
    #[test]
    fn an_sos_is_sent_again_until_acknowledged() {
        let d = idn_common::testing::TempDir::new("voice-sos-again");
        let (h, events, (truck, _truck_rx), (ann, mut rx)) = hub(d.path());
        h.st.lock_ok().settings.sos_realert_s = 30;
        let id = h.sos(truck, None, "help").unwrap();
        assert_eq!(alerts(&mut rx), [(1, false)]);
        h.tick();
        assert!(alerts(&mut rx).is_empty(), "too soon");
        // Sent last 31 s ago.
        let long_ago = || {
            let mut st = h.st.lock_ok();
            let a = st.alerts.get_mut(&id).unwrap();
            a.sent = Instant::now().checked_sub(Duration::from_secs(31)).unwrap();
        };
        long_ago();
        h.tick();
        assert_eq!(alerts(&mut rx), [(1, true)]);
        h.tick();
        assert!(alerts(&mut rx).is_empty(), "its time starts again");
        idn_common::testing::wait_for("the event", Duration::from_secs(10), || {
            let all = events.0.lock_ok();
            all.iter()
                .any(|e| e["event"] == "sos_realert" && e["id"].as_u64() == Some(id))
        });
        // Pressed again: the same alert, told at once.
        assert_eq!(h.sos(truck, None, "").unwrap(), id);
        assert_eq!(alerts(&mut rx), [(2, false)]);
        // 0: never by itself.
        h.st.lock_ok().settings.sos_realert_s = 0;
        long_ago();
        h.tick();
        assert!(alerts(&mut rx).is_empty());
        h.st.lock_ok().settings.sos_realert_s = 30;
        h.sos_ack(id, "ann", Some(ann)).unwrap();
        h.tick();
        assert!(alerts(&mut rx).is_empty());
        assert!(h.sos_list().is_empty());
    }

    /// Pressed and acknowledged in a loop, dispatch is told so many times a minute and no
    /// more; the last press, not acknowledged, is told once the minute has room, and
    /// another's comes at once.
    #[test]
    fn an_sos_in_a_loop_does_not_flood_dispatch() {
        let d = idn_common::testing::TempDir::new("voice-sos-loop");
        let (h, _events, (truck, _truck_rx), (ann, mut rx)) = hub(d.path());
        h.st.lock_ok().settings.sos_per_min = 10;
        let mut last = 0;
        for i in 0..100 {
            last = h.sos(truck, None, "").unwrap();
            if i < 99 {
                h.sos_ack(last, "ann", Some(ann)).unwrap();
            }
        }
        assert_eq!(alerts(&mut rx).len(), 10);
        h.tick();
        assert!(alerts(&mut rx).is_empty());
        assert_eq!(h.sos_list().len(), 1, "it is there all the same");
        // Another handset's first press.
        h.handset_add("Truck 2").unwrap();
        let (two, _) = h.handset_issue("Truck 2").unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let two = h.connect(h.handset_who(&two), tx).unwrap().0;
        h.sos(two, None, "").unwrap();
        assert_eq!(alerts(&mut rx), [(1, false)]);
        // The minute over.
        h.st.lock_ok().sos_told.clear();
        h.tick();
        assert_eq!(alerts(&mut rx), [(1, false)]);
        // Pressed again and again while it is open: told, then counted alone.
        for _ in 0..50 {
            assert_eq!(h.sos(truck, None, "").unwrap(), last);
        }
        assert_eq!(alerts(&mut rx).len(), 9);
        h.finish_recordings();
        let (kept, _) = h.store.open_sos(0).unwrap();
        assert_eq!(kept.iter().map(|r| r.count).max(), Some(51));
    }

    /// A press and an acknowledgement at the same moment: whoever follows the events is
    /// never told of the alert after it was acknowledged, and none opens again at the next
    /// start.
    #[test]
    fn no_event_of_an_alert_comes_after_its_acknowledgement() {
        let d = idn_common::testing::TempDir::new("voice-sos-order");
        let (h, events, (truck, _truck_rx), (_ann, _rx)) = hub(d.path());
        for _ in 0..100 {
            let id = h.sos(truck, None, "").unwrap();
            std::thread::scope(|s| {
                s.spawn(|| h.sos(truck, None, "").unwrap());
                s.spawn(|| h.sos_ack(id, "ann", None).unwrap());
            });
            // (The press came second: an alert of its own.)
            for a in h.sos_list() {
                h.sos_ack(a["id"].as_u64().unwrap(), "ann", None).unwrap();
            }
        }
        let last = h.sos(truck, None, "").unwrap();
        h.sos_ack(last, "ann", None).unwrap();
        let acknowledged = |all: &[Value], id: u64| {
            all.iter()
                .position(|e| e["event"] == "sos_ack" && e["id"].as_u64() == Some(id))
        };
        idn_common::testing::wait_for("the last event", Duration::from_secs(10), || {
            acknowledged(&events.0.lock_ok(), last).is_some()
        });
        let all = events.0.lock_ok();
        for (i, e) in all.iter().enumerate().filter(|(_, e)| e["event"] == "sos") {
            let ack = acknowledged(&all, e["id"].as_u64().unwrap());
            assert!(ack.is_none_or(|a| a > i), "{e} after its acknowledgement");
        }
        h.store.flush().unwrap();
        assert!(h.store.open_sos(0).unwrap().0.is_empty());
    }
}
