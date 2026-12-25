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
}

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
        }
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
    /// same alert; later ones, still unacknowledged, send it again (`count`). Its number.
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
        let merge = Duration::from_secs(st.settings.sos_merge_s as u64);
        let open = st.alerts.values_mut().find(|a| a.raised.is_same(&raised));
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
            // one merged into the last within `sos_merge_s` doesn't alert dispatch again.
            a.count += 1;
            a.time_ms = now;
            if quiet {
                let (id, rec) = (a.id, a.record(None));
                drop(st);
                self.store.put_sos(&rec);
                return Ok(id);
            }
            a.raised = raised;
            a.from = from.clone();
            a.from_id = from_id;
            a.sent = Instant::now();
            a.id
        } else {
            let id = st.next_alert;
            st.next_alert += 1;
            st.alerts.insert(
                id,
                Alert {
                    id,
                    log: self.store.next_sos(),
                    raised,
                    from: from.clone(),
                    from_id,
                    first_ms: now,
                    time_ms: now,
                    position,
                    text,
                    count: 1,
                    last: Instant::now(),
                    sent: Instant::now(),
                },
            );
            id
        };
        let rec = st.alerts[&id].record(None);
        let a = st.alerts[&id].json();
        for s in st
            .sessions
            .values()
            .filter(|s| is_dispatch(&s.who, &st.settings))
        {
            send(s, json!({"t": "sos", "sos": a}));
        }
        drop(st);
        self.store.put_sos(&rec);
        let mut ev = a.clone();
        ev["event"] = json!("sos");
        self.host.publish("events", &ev, false);
        self.host.audit(&from, "voice.sos", a);
        let on = match &rec.raised {
            SosFrom::Handset { handset, .. } => format!("handset {handset}"),
            SosFrom::Person { person_id, .. } => format!("person {person_id}"),
        };
        crate::log_as(
            self.log_name.as_deref(),
            &format!("voice: SOS from {from} ({on}), alert {id}"),
        );
        Ok(id)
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
        for s in st
            .sessions
            .values()
            .filter(|s| is_dispatch(&s.who, &st.settings) || a.is_of(&s.who))
        {
            send(s, m.clone());
        }
        drop(st);
        self.store.put_sos(&a.record(Some((now, by))));
        let (handset, person) = raised_json(&a.raised);
        let detail = json!({
            "id": id, "handset": handset, "person": person, "from": a.from,
            "by": by, "time_ms": now,
        });
        let mut ev = detail.clone();
        ev["event"] = json!("sos_ack");
        self.host.publish("events", &ev, false);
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
            .filter(|a| a.sent.elapsed() >= every)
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
