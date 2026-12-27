//! Machines' requests to applications (§SM.11): published, waited for, and answered.

use super::*;
use crate::link::server::machine_limits::{
    Limit, REQUEST_IN_EVENT, REQUEST_MOST, REQUESTS_WAITING,
};
use idn_common::code::Code;

impl SiteManager {
    /// A machine's request (§SM.11): published to `idn/<machine>/req/<type>` with the
    /// response topic `idn/<machine>/res/<id>`, and journalled as a `request` event (the
    /// API's event stream, `idn/site/events`); the first answer, on MQTT or through
    /// [`answer_request`](Self::answer_request), goes back. Waits 60 seconds for one.
    ///
    /// A machine has [`InboxLimits::requests_max`] waiting at most, each of
    /// [`REQUEST_MOST`] bytes at most, and sends only so many a second; more are refused. The
    /// event has the payload up to [`REQUEST_IN_EVENT`] bytes, else `payload_cut` and
    /// `payload_bytes`. (One machine's requests filled the disk through the journal, and the
    /// memory of whoever read its events.)
    pub(in crate::link::server) async fn machine_request(
        &self,
        fp: &str,
        mut it: Item,
    ) -> (u8, Vec<u8>) {
        let Some(m) = self.machine(fp) else {
            return (wire::ST_UNKNOWN, Vec::new());
        };
        if !wire::valid_kind(&it.kind) {
            return wire::refused(
                wire::ST_REFUSED,
                Code::BadRequest.why("a request's type: letters, digits, '.', '-', '_'"),
            );
        }
        // (An application's endpoint has the events alone, no broker: a request it couldn't
        // read whole is refused to the machine instead.)
        let bytes = it.payload.len();
        let most = match self.0.cfg.endpoint.is_some() {
            true => REQUEST_IN_EVENT,
            false => REQUEST_MOST,
        };
        if bytes > most {
            return wire::refused(
                wire::ST_REFUSED,
                Code::TooLarge.why(format_args!("a request of {bytes} bytes: {most} at most")),
            );
        }
        if !self.request_allowed(fp) {
            self.limit_hit(fp, Limit::Requests);
            return wire::refused(
                wire::ST_REFUSED,
                Code::TooMany.why("too many requests from this machine: try again later"),
            );
        }
        let id = it.id_hex();
        let (tx, rx) = tokio::sync::oneshot::channel();
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut w = self.0.answers.lock_ok();
            // Another machine's request waits under this id: it keeps it (the id is what
            // the application answers by).
            if w.get(&id).is_some_and(|a| a.fp != fp) {
                return (
                    wire::ST_REFUSED,
                    b"a request with this id is waiting already".to_vec(),
                );
            }
            let others = |(i, a): &(&String, &Waiting)| a.fp == fp && **i != id;
            let its = w.iter().filter(others).count();
            if its >= self.0.cfg.inbox.requests_max || w.len() >= REQUESTS_WAITING {
                drop(w);
                self.limit_hit(fp, Limit::Requests);
                return wire::refused(
                    wire::ST_REFUSED,
                    Code::TooMany.why("too many requests are waiting for an answer already"),
                );
            }
            // The same machine asking again (sent anew after its link came back): the
            // newer waits, the older's stream being gone.
            w.insert(
                id.clone(),
                Waiting {
                    fp: fp.to_owned(),
                    topic: m.topic.clone(),
                    serial,
                    tx,
                },
            );
        }
        // (Its place given up however this ends: the link gone, too.)
        let _place = Place {
            sm: self,
            id: &id,
            serial,
        };
        let expires_ms = wire::now_ms() + 60_000;
        // The payload as JSON when it is JSON, else base64.
        let mut ev = serde_json::json!({
            "event": "request",
            "request": id,
            "machine": m.topic,
            "fingerprint": m.fingerprint,
            "name": m.name,
            "item_type": it.kind,
            "expires_ms": expires_ms,
        });
        if bytes > REQUEST_IN_EVENT {
            ev["payload_cut"] = true.into();
            ev["payload_bytes"] = bytes.into();
        } else {
            match serde_json::from_slice::<serde_json::Value>(&it.payload) {
                Ok(j) => ev["payload"] = j,
                Err(_) => ev["payload_b64"] = b64(&it.payload).into(),
            }
        }
        // (Moved into its message, and let go once published: nothing of it is held for the
        // wait.)
        let payload = std::mem::take(&mut it.payload);
        let mut msg = Msg::new(&topic::request(&m.topic, &it.kind), payload, 1, false);
        msg.props.response_topic = Some(topic::response(&m.topic, &id));
        msg.props.correlation = Some(it.id.to_vec());
        msg.props.user = vec![
            ("id".into(), id.clone()),
            ("machine".into(), m.topic.clone()),
            ("time_ms".into(), it.time_ms.to_string()),
            ("tags".into(), tags_text(&m.tags)),
        ];
        msg.props.expires_ms = Some(expires_ms);
        let _ = self.0.broker.publish(&msg);
        drop(msg);
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.journal(ev)).await;
        match tokio::time::timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(a)) => a,
            _ => (
                wire::ST_TIMEOUT,
                b"the application didn't answer in time".to_vec(),
            ),
        }
    }
}

/// A machine's request waiting among [`Shared::answers`]: taken out when it is dropped, if it
/// is still there and its own (the machine may have asked again meanwhile).
struct Place<'a> {
    sm: &'a SiteManager,
    id: &'a str,
    serial: u64,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut w = self.sm.0.answers.lock_ok();
        if w.get(self.id).is_some_and(|a| a.serial == self.serial) {
            w.remove(self.id);
        }
    }
}

impl SiteManager {
    /// Answers machine request `id` (§SM.11: `POST /api/requests/{id}/answer`) with
    /// `status` (a link status: 0 is OK) and `payload`; false if it isn't waiting (answered
    /// already, timed out, or never asked).
    pub fn answer_request(&self, id: &str, status: u8, payload: Vec<u8>) -> bool {
        // (Taken out of the lock before it is sent.)
        let waiting = self.0.answers.lock_ok().remove(id);
        match waiting {
            Some(a) => a.tx.send((status, payload)).is_ok(),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A large request's event says its size and leaves the payload out; one over the largest,
    /// or with a type that isn't one, is refused; a machine has so many waiting, and another
    /// machine's is still taken. A place is given up when the wait is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_machines_requests_are_limited() {
        let d = idn_common::testing::TempDir::new("idn-sm-requests-limited");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let (a, b) = ("a1".repeat(32), "b2".repeat(32));
        for fp in [&a, &b] {
            let hello = serde_json::json!({ "name": &fp[..2] });
            sm.record_at_link(fp, &hello).unwrap();
        }
        let ask = |fp: &str, kind: &str, bytes: usize| {
            let it = Item::new(wire::OP_REQUEST, kind, vec![0xff; bytes]);
            let (sm, fp) = (sm.clone(), fp.to_owned());
            tokio::spawn(async move { sm.machine_request(&fp, it).await })
        };
        let code = |p: &[u8]| idn_common::code::Refusal::read(p, Code::Internal).code;
        let (st, p) = ask(&a, "Not a type", 1).await.unwrap();
        assert_eq!((st, code(&p)), (wire::ST_REFUSED, Code::BadRequest));
        let (st, p) = ask(&a, "scan", REQUEST_MOST + 1).await.unwrap();
        assert_eq!((st, code(&p)), (wire::ST_REFUSED, Code::TooLarge));
        let mut waits: Vec<_> = (0..REQUESTS_MAX)
            .map(|i| ask(&a, "scan", if i == 0 { 1 << 20 } else { 1 }))
            .collect();
        let waiting = async |n: usize| {
            for _ in 0..500 {
                if sm.0.answers.lock_ok().len() == n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("not {n} waiting");
        };
        waiting(REQUESTS_MAX).await;
        let (st, p) = ask(&a, "scan", 1).await.unwrap();
        assert_eq!((st, code(&p)), (wire::ST_REFUSED, Code::TooMany));
        assert_eq!(sm.0.limits.over(&a), ["requests_limit"]);
        waits.push(ask(&b, "scan", 1));
        waiting(REQUESTS_MAX + 1).await;
        let mut large = None;
        for _ in 0..500 {
            let all = sm.journal_after(0, 1000).unwrap();
            large = all.into_iter().find(|e| e["payload_cut"] == true);
            if large.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let large = large.expect("the large one's event");
        assert_eq!(large["payload_bytes"], 1 << 20);
        assert!(large.to_string().len() < 100 << 10);
        assert!(large["payload"].is_null() && large["payload_b64"].is_null());
        for w in &waits {
            w.abort();
        }
        waiting(0).await;
        sm.shutdown().await;
    }
}
