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
}

/// Audit records waiting at most; past it the oldest go, logged (a database gone for long).
const AUDITS_MAX: usize = 10_000;

/// What waits to be published: a retained topic's newest only (never dropped: a "left"
/// lost to a full queue kept someone present on the broker), up to 256 others
/// (events, messages; the oldest go first); and audit records, [`AUDITS_MAX`] at most.
#[derive(Default)]
struct Publishing {
    q: Mutex<Waiting>,
    ready: std::sync::Condvar,
}

impl QueuedHost {
    pub(super) fn wrap(inner: Arc<dyn Host>, log_name: Option<String>) -> Arc<dyn Host> {
        let queue = Arc::new(Publishing::default());
        let (host, q) = (inner.clone(), queue.clone());
        // (Ends when the hub, and so this host, goes: `stop` set by its Drop.)
        let _ = std::thread::Builder::new()
            .name("idn-voice-publish".into())
            .spawn(move || {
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
                        host.audit(&who, &action, detail);
                    }
                    for (topic, body) in kept {
                        host.publish(&topic, &body, true);
                    }
                    for (topic, body) in others {
                        host.publish(&topic, &body, false);
                    }
                }
            });
        Arc::new(QueuedHost {
            inner,
            queue,
            log_name,
        })
    }
}

impl Drop for QueuedHost {
    fn drop(&mut self) {
        self.queue.q.lock_ok().stop = true;
        self.queue.ready.notify_all();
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
    fn password_stamp(&self, name: &str) -> Option<u64> {
        self.inner.password_stamp(name)
    }
    fn site_token(&self, token: &str) -> Option<crate::User> {
        self.inner.site_token(token)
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
            if g.others.len() >= 256 {
                g.others.pop_front();
            }
            g.others.push_back((topic.to_owned(), body.clone()));
        }
        drop(g);
        self.queue.ready.notify_one();
    }
}
