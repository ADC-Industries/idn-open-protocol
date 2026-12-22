//! The SOS button (§V.13.7): a handset's alert, sent to dispatch until one acknowledges
//! it.

use super::{Hub, Sid, State, is_dispatch, now_ms, send};
use crate::store::SosRecord;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// An SOS alert not yet acknowledged.
pub(crate) struct Alert {
    id: u64,
    /// Its number in the store's SOS log, which keeps it after it is acknowledged.
    log: u64,
    handset_id: String,
    handset: String,
    from: String,
    /// Who pressed it, for good (`driver:…` or `handset:…`).
    from_id: Option<String>,
    driver: Option<String>,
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
            handset_id: r.handset_id.clone(),
            handset: r.handset.clone(),
            from: r.from.clone(),
            from_id: r.from_id.clone(),
            driver: r.driver.clone(),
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

    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "handset": {"id": self.handset_id, "name": self.handset},
            "from": self.from,
            "driver": self.driver,
            "first_ms": self.first_ms,
            "time_ms": self.time_ms,
            "position": self.position,
            "text": self.text,
            "count": self.count,
        })
    }

    /// As the store's SOS log keeps it, acknowledged (`ack`: when, by whom) or not.
    pub(super) fn record(&self, ack: Option<(i64, &str)>) -> SosRecord {
        SosRecord {
            key: self.log,
            alert: self.id,
            handset_id: self.handset_id.clone(),
            handset: self.handset.clone(),
            from: self.from.clone(),
            from_id: self.from_id.clone(),
            driver: self.driver.clone(),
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

impl Hub {
    /// A handset's SOS (its radio's button): to every session with the dispatch
    /// permission (and those that connect later) until one acknowledges it, the audit, the
    /// log and MQTT `events`. Presses within the site's `sos_merge_s` of the last are the
    /// same alert; later ones, still unacknowledged, send it again (`count`). Its number.
    pub fn sos(&self, sid: Sid, position: Option<Value>, text: &str) -> Result<u64, String> {
        let position = match position {
            None => None,
            Some(p) => match (p["lat"].as_f64(), p["lon"].as_f64()) {
                (Some(lat), Some(lon))
                    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
                {
                    Some(json!({"lat": lat, "lon": lon}))
                }
                _ => return Err("position: {\"lat\", \"lon\"} in degrees".into()),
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
            return Err("gone".into());
        };
        let Some(tag) = s.who.handset.clone() else {
            return Err("SOS is for handsets".into());
        };
        let from = s.who.name.clone();
        let from_id = s.who.ident.clone();
        let now = now_ms();
        let merge = Duration::from_secs(st.settings.sos_merge_s as u64);
        let id = if let Some(a) = st.alerts.values_mut().find(|a| a.handset_id == tag.id) {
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
                    handset_id: tag.id.clone(),
                    handset: tag.name.clone(),
                    from: from.clone(),
                    from_id,
                    driver: tag.driver.clone(),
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
        crate::log_as(
            self.log_name.as_deref(),
            &format!("voice: SOS from {from} (handset {}), alert {id}", tag.name),
        );
        Ok(id)
    }

    /// SOS alert `id` acknowledged by `by` (a dispatcher's session `from`, else the API
    /// or MQTT): taken off every dispatcher's list, the handset told, audited.
    pub fn sos_ack(&self, id: u64, by: &str, from: Option<Sid>) -> Result<(), String> {
        let mut st = self.st.lock_ok();
        if let Some(sid) = from {
            let ok = st
                .sessions
                .get(&sid)
                .is_some_and(|s| is_dispatch(&s.who, &st.settings));
            if !ok {
                return Err("acknowledging an SOS is for dispatch".into());
            }
        }
        let a = st
            .alerts
            .remove(&id)
            .ok_or("no such SOS (acknowledged already?)")?;
        let now = now_ms();
        let m = json!({"t": "sos_ack", "id": id, "by": by, "time_ms": now});
        for s in st.sessions.values().filter(|s| {
            is_dispatch(&s.who, &st.settings)
                || s.who.handset.as_ref().is_some_and(|h| h.id == a.handset_id)
        }) {
            send(s, m.clone());
        }
        drop(st);
        self.store.put_sos(&a.record(Some((now, by))));
        let detail = json!({
            "id": id, "handset": {"id": a.handset_id, "name": a.handset}, "from": a.from,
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
