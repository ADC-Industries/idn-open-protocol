//! The SOS button (§V.13.7): a handset's alert, sent to dispatch until one acknowledges
//! it.

use super::{Hub, Sid, State, is_dispatch, now_ms, send};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// An SOS alert not yet acknowledged.
pub(crate) struct Alert {
    id: u64,
    handset_id: String,
    handset: String,
    from: String,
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
                return Ok(a.id);
            }
            a.from = from.clone();
            a.sent = Instant::now();
            a.id
        } else {
            let id = st.next_alert;
            st.next_alert += 1;
            st.alerts.insert(
                id,
                Alert {
                    id,
                    handset_id: tag.id.clone(),
                    handset: tag.name.clone(),
                    from: from.clone(),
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
        let a = st.alerts[&id].json();
        for s in st
            .sessions
            .values()
            .filter(|s| is_dispatch(&s.who, &st.settings))
        {
            send(s, json!({"t": "sos", "sos": a}));
        }
        drop(st);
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
