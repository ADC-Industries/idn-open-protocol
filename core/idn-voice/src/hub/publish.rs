//! The host wrapper that hands the hub's MQTT publishing and its audit records to a
//! thread of its own.

use super::*;

/// The host, its MQTT publishing and audit records handed to a thread of its own: the hub
/// publishes under its lock (presence as sessions come and go, talks' events), every
/// talker's sound goes through that lock, and a retained message waits for the site
/// broker's disk (a guest joining stalled every channel's sound for a disk
/// sync). An audit record waits for the site's database (Postgres: a round trip), and was
/// written from Voice's own runtime, which carries everyone's sound.
pub(super) struct QueuedHost {
    inner: Arc<dyn Host>,
    queue: Arc<Publishing>,
    /// Its Voice's name in log lines ([`crate::VoiceConfig::log_name`]).
    log_name: Option<String>,
    /// Its thread, and what tells when it has ended (nothing is sent: the sender goes
    /// with the thread).
    ended: Mutex<Option<(std::thread::ThreadId, std::sync::mpsc::Receiver<()>)>>,
}

/// What waits for the host.
#[derive(Default)]
struct Waiting {
    /// Retained topics' newest.
    kept: BTreeMap<String, Value>,
    /// The other publications, in order.
    others: std::collections::VecDeque<(String, Value)>,
    /// Audit records, in order: who, the action, its detail.
    audits: std::collections::VecDeque<(String, String, Value)>,
    /// The host is gone.
    stop: bool,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.kept.is_empty() && self.others.is_empty() && self.audits.is_empty()
    }

    /// A publication that isn't retained put last in line. With [`OTHERS_MAX`] waiting the
    /// oldest goes for it, one of an SOS only when nothing else waits. (Enough people
    /// talking at once while the broker was slow pushed an SOS out.)
    fn push(&mut self, topic: &str, body: &Value) {
        if self.others.len() >= OTHERS_MAX {
            let i = self.others.iter().position(|(t, b)| !is_sos(t, b));
            self.others.remove(i.unwrap_or(0));
        }
        self.others.push_back((topic.to_owned(), body.clone()));
    }
}

/// Whether a publication ([`Host::publish`]) is an SOS's: raised, sent again or acknowledged.
pub fn is_sos(topic: &str, body: &Value) -> bool {
    topic == "events"
        && body["event"]
            .as_str()
            .is_some_and(|e| matches!(e, "sos" | "sos_realert" | "sos_ack"))
}

/// Publications that aren't retained waiting at most.
const OTHERS_MAX: usize = 256;

/// Audit records waiting at most; past it the oldest go, logged (a database gone for long).
const AUDITS_MAX: usize = 10_000;

/// What waits to be published: a retained topic's newest only (never dropped: a "left"
/// lost to a full queue kept someone present on the broker), up to [`OTHERS_MAX`] others
/// (events, messages; the oldest go first, an SOS last of all); and audit records, [`AUDITS_MAX`] at most.
#[derive(Default)]
struct Publishing {
    q: Mutex<Waiting>,
    ready: std::sync::Condvar,
}

/// The most a host let go of waits for its thread to publish what is still queued and
/// end.
const ENDED_WITHIN: Duration = Duration::from_secs(1);

impl QueuedHost {
    pub(super) fn wrap(inner: Arc<dyn Host>, log_name: Option<String>) -> Arc<dyn Host> {
        let queue = Arc::new(Publishing::default());
        let (host, q, name) = (inner.clone(), queue.clone(), log_name.clone());
        let (done, ended) = std::sync::mpsc::channel::<()>();
        // (Ends when the hub, and so this host, goes: `stop` set by its Drop, which waits
        // for it.)
        let thread = std::thread::Builder::new()
            .name("idn-voice-publish".into())
            .spawn(move || {
                publish_all(host, &q, name.as_deref());
                // Told only once the host it held (and what that holds: the site's
                // broker and its database) is let go.
                drop(done);
            });
        Arc::new(QueuedHost {
            inner,
            queue,
            log_name,
            ended: Mutex::new(thread.ok().map(|t| (t.thread().id(), ended))),
        })
    }
}

/// The thread's work: what is queued handed to `host` until the queue is stopped and
/// empty; `host` dropped as it returns. A call of the host's that panics loses what it was
/// given, nothing after it.
fn publish_all(host: Arc<dyn Host>, q: &Publishing, log_name: Option<&str>) {
    let panicked = idn_common::log::Troubles::new();
    let publish = |topic: &str, body: &Value, retain: bool| {
        super::cleanup::guarded(log_name, &panicked, "the host's publishing", || {
            host.publish(topic, body, retain);
        });
    };
    loop {
        let (kept, others, audits) = {
            let mut g = q.q.lock_ok();
            while g.is_empty() && !g.stop {
                g = q.ready.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            if g.stop && g.is_empty() {
                return;
            }
            (
                std::mem::take(&mut g.kept),
                std::mem::take(&mut g.others),
                std::mem::take(&mut g.audits),
            )
        };
        for (who, action, detail) in audits {
            super::cleanup::guarded(log_name, &panicked, "the host's audit", || {
                host.audit(&who, &action, detail);
            });
        }
        for (topic, body) in kept {
            publish(&topic, &body, true);
        }
        for (topic, body) in others {
            publish(&topic, &body, false);
        }
    }
}

impl Drop for QueuedHost {
    /// Its thread stopped, and waited for ([`ENDED_WITHIN`] at most) until it has
    /// published what was queued and let go of the host: what the host holds (the
    /// site's broker, its database) is closed by the time the hub's drop returns, not a
    /// moment later on that thread. (Not waited for on that thread itself.)
    fn drop(&mut self) {
        self.queue.q.lock_ok().stop = true;
        self.queue.ready.notify_all();
        let ended = self.ended.lock_ok().take();
        if let Some((id, ended)) = ended
            && id != std::thread::current().id()
        {
            let _ = ended.recv_timeout(ENDED_WITHIN);
        }
    }
}

impl Host for QueuedHost {
    fn session_user(&self, headers: &axum::http::HeaderMap) -> Option<crate::User> {
        self.inner.session_user(headers)
    }
    fn login(
        &self,
        name: &str,
        password: &str,
        from: std::net::IpAddr,
    ) -> Result<crate::User, crate::LoginRefused> {
        self.inner.login(name, password, from)
    }
    fn users(&self) -> Vec<crate::User> {
        self.inner.users()
    }
    fn audit(&self, who: &str, action: &str, detail: Value) {
        let mut g = self.queue.q.lock_ok();
        if g.audits.len() >= AUDITS_MAX
            && let Some((w, a, _)) = g.audits.pop_front()
        {
            crate::log_as(
                self.log_name.as_deref(),
                &format!("voice: an audit record ({w}: {a}) dropped: {AUDITS_MAX} waiting"),
            );
        }
        g.audits
            .push_back((who.to_owned(), action.to_owned(), detail));
        drop(g);
        self.queue.ready.notify_one();
    }
    fn trusted_proxy(&self, peer: std::net::IpAddr) -> bool {
        self.inner.trusted_proxy(peer)
    }
    fn is_program(&self, headers: &axum::http::HeaderMap) -> bool {
        self.inner.is_program(headers)
    }
    fn still_signed_in(&self, headers: &axum::http::HeaderMap) -> bool {
        self.inner.still_signed_in(headers)
    }
    fn password_stamp(&self, name: &str) -> Option<u64> {
        self.inner.password_stamp(name)
    }
    fn site_token(&self, token: &str) -> Option<crate::User> {
        self.inner.site_token(token)
    }
    fn vouches(&self) -> bool {
        self.inner.vouches()
    }
    fn sign_in_closed(&self) -> Option<Refusal> {
        self.inner.sign_in_closed()
    }
    fn unanswered(&self, headers: &axum::http::HeaderMap) -> Option<Refusal> {
        self.inner.unanswered(headers)
    }
    fn site_state(&self) -> Option<Value> {
        self.inner.site_state()
    }
    fn public_urls(&self) -> Vec<String> {
        self.inner.public_urls()
    }
    fn link_addrs(&self) -> Vec<String> {
        self.inner.link_addrs()
    }
    fn publish(&self, topic: &str, body: &Value, retain: bool) {
        let mut g = self.queue.q.lock_ok();
        if retain {
            g.kept.insert(topic.to_owned(), body.clone());
        } else {
            g.push(topic, body);
        }
        drop(g);
        self.queue.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose calls panic now and then is given everything after them all the same.
    #[test]
    fn a_host_that_panics_is_still_told_the_rest() {
        struct Shaky(Mutex<Vec<String>>);
        impl Host for Shaky {
            fn session_user(&self, _: &axum::http::HeaderMap) -> Option<crate::User> {
                None
            }
            fn login(
                &self,
                _: &str,
                _: &str,
                _: std::net::IpAddr,
            ) -> Result<crate::User, crate::LoginRefused> {
                Err(crate::LoginRefused::Wrong)
            }
            fn users(&self) -> Vec<crate::User> {
                Vec::new()
            }
            fn audit(&self, _: &str, action: &str, _: Value) {
                assert!(action != "bad", "as asked");
                self.0.lock_ok().push(action.to_owned());
            }
            fn publish(&self, topic: &str, _: &Value, _: bool) {
                assert!(topic != "bad", "as asked");
                self.0.lock_ok().push(topic.to_owned());
            }
        }
        let host = Arc::new(Shaky(Mutex::default()));
        let q = QueuedHost::wrap(host.clone(), None);
        for what in ["bad", "one", "bad", "two"] {
            q.audit("ann", what, json!({}));
            q.publish(what, &json!({}), false);
        }
        idn_common::testing::wait_for("told", Duration::from_secs(10), || {
            host.0.lock_ok().len() == 4
        });
    }

    /// More talks than may wait push out the oldest talks and messages, never an SOS; SOS
    /// alone, the oldest goes.
    #[test]
    fn talk_never_pushes_out_an_sos() {
        let mut w = Waiting::default();
        let sos = |id: usize| json!({"event": "sos", "id": id});
        w.push("messages/Crew", &json!({"seq": 1}));
        w.push("events", &sos(1));
        w.push("events", &json!({"event": "sos_ack", "id": 1}));
        w.push("events", &json!({"event": "sos_realert", "id": 2}));
        for n in 0..2 * OTHERS_MAX {
            w.push("events", &json!({"event": "talk_start", "n": n}));
        }
        assert_eq!(w.others.len(), OTHERS_MAX);
        let first: Vec<&str> = w
            .others
            .iter()
            .take(4)
            .map(|(_, b)| b["event"].as_str().unwrap())
            .collect();
        assert_eq!(first, ["sos", "sos_ack", "sos_realert", "talk_start"]);
        // The newest talks are the ones kept, in order.
        let oldest = 2 * OTHERS_MAX - (OTHERS_MAX - 3);
        assert_eq!(w.others[3].1["n"], oldest);
        assert_eq!(w.others.back().unwrap().1["n"], 2 * OTHERS_MAX - 1);
        // Nothing but SOS: held to as many all the same.
        for n in 10..10 + 2 * OTHERS_MAX {
            w.push("events", &sos(n));
        }
        assert_eq!(w.others.len(), OTHERS_MAX);
        assert!(w.others.iter().all(|(t, b)| is_sos(t, b)));
        assert_eq!(w.others.back().unwrap().1["id"], 9 + 2 * OTHERS_MAX);
    }
}
