//! The health (`GET /api/health`): what it answers, read without ever being held up by a
//! database, the inbox's depth in it, and the QUIC door's part.

use super::*;

/// The most a health waits for what it reads in the database: past it the last one read is
/// given.
const HEALTH_WAITS: Duration = Duration::from_millis(500);

impl SiteManager {
    /// What `GET /api/health` answers. Never held up by a database: what isn't read within
    /// [`HEALTH_WAITS`] is given as it was last read, with `store` saying since when the
    /// database gives no answer. (A check with a limit of a few seconds took the program for
    /// dead while only its database was away.)
    pub fn health(&self) -> serde_json::Value {
        if !self.0.store.is_postgres() {
            return serde_json::to_value(self.health_now()).unwrap_or_default();
        }
        let (me, rt) = (self.clone(), tokio::runtime::Handle::try_current().ok());
        let read = move || {
            let _in = rt.as_ref().map(|h| h.enter());
            let v = serde_json::to_value(me.health_now()).unwrap_or_default();
            // (Perhaps the last one of it: let go of inside the runtime.)
            drop(me);
            v
        };
        match self.0.sidecar.health.get(HEALTH_WAITS, read) {
            latest::Answer::Now(v) => v,
            latest::Answer::Before(last) => self.health_before(last),
        }
    }

    /// [`health`](Self::health) for a task: on a thread of its own, never behind the calls
    /// that wait for the database on the runtime's threads for blocking work.
    pub(crate) async fn health_soon(&self) -> io::Result<serde_json::Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        std::thread::Builder::new()
            .name("idn-sm-health".into())
            .spawn(move || {
                let _in = rt.enter();
                let v = me.health();
                drop(me);
                let _ = tx.send(v);
            })?;
        rx.await.map_err(io::Error::other)
    }

    /// The health `last` read, with what is known now without the database; none was read
    /// yet: that alone, no machine counted.
    fn health_before(&self, last: Option<serde_json::Value>) -> serde_json::Value {
        let mut v = last.unwrap_or_else(|| {
            let none = Health {
                ok: true,
                version: env!("CARGO_PKG_VERSION"),
                sidecar: self.sidecar().is_some(),
                stopping: false,
                store: self.store_health(),
                revocations_first: self.revocations_first(),
                revocations_applied: false,
                machines: 0,
                online: 0,
                inbox_waiting: None,
                inbox_oldest_age_ms: None,
                inbox_by_machine: Vec::new(),
                stream_connected: self.stream_connected(),
                voice_notices_dropped: 0,
                voice_recordings: None,
                voice: None,
                voice_elsewhere: None,
                voice_error: None,
                voice_retry_at_ms: None,
                door: None,
                refused: self.refused_health(),
            };
            serde_json::to_value(none).unwrap_or_default()
        });
        v["ok"] = (!self.stopping()).into();
        v["stopping"] = self.stopping().into();
        v["store"] = serde_json::to_value(self.store_health()).unwrap_or_default();
        v["revocations_applied"] = self.revocations_applied().into();
        v["stream_connected"] = self.stream_connected().into();
        v["voice_error"] = self.voice_trouble().into();
        v["voice_retry_at_ms"] = self.voice_retry_at_ms().into();
        v["voice_notices_dropped"] = self.0.sidecar.voice_dropped.load(Ordering::Relaxed).into();
        v
    }

    /// How the store does, as it knows without asking.
    fn store_health(&self) -> StoreHealth {
        // (Its broker's store too, a database of its own: what waits for a machine or a
        // client is kept there.)
        let others = self.0.sidecar.databases.lock_ok();
        let behind = self.0.store.files_behind();
        StoreHealth {
            failing_since_ms: others
                .iter()
                .filter_map(|(_, p)| p.failing_since_ms())
                .chain(self.0.store.failing_since_ms())
                .min(),
            files_behind_since_ms: behind.map(|b| b.since_ms),
            files_behind: behind.map_or(0, |b| b.files),
        }
    }

    /// Whether the event stream is connected now.
    fn stream_connected(&self) -> bool {
        self.0
            .sidecar
            .stream
            .lock_ok()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// The health, read now.
    fn health_now(&self) -> Health {
        // The machines as `GET /api/machines` lists them (every way connected), revoked
        // ones left out.
        let a = self.authority();
        let list = crate::status::machine_list(
            &a.devices(),
            &a.node_reports(),
            &self.link_sides(),
            // (Counted only: their tags aren't read.)
            &Default::default(),
            &serde_json::Value::Null,
        );
        let machines: Vec<_> = list.iter().filter(|m| !m.revoked).collect();
        let online = machines.iter().filter(|m| m.online).count();
        let depth = self.inbox_depth(wire::now_ms());
        if let Err(e) = &depth {
            self.log(&format!("site manager: health: the inbox: {e}"));
        }
        let depth = depth.ok();
        let found = self.voice_found();
        Health {
            ok: !self.stopping(),
            version: env!("CARGO_PKG_VERSION"),
            sidecar: self.sidecar().is_some(),
            stopping: self.stopping(),
            store: self.store_health(),
            revocations_first: self.revocations_first(),
            revocations_applied: self.revocations_applied(),
            machines: machines.len(),
            online,
            inbox_waiting: depth.as_ref().map(|d| d.waiting),
            inbox_oldest_age_ms: depth.as_ref().and_then(|d| d.oldest_age_ms),
            inbox_by_machine: depth.map(|d| d.machines).unwrap_or_default(),
            stream_connected: self.stream_connected(),
            voice_notices_dropped: self.0.sidecar.voice_dropped.load(Ordering::Relaxed),
            voice_recordings: found.as_ref().and_then(|f| f.recordings()).map(|s| {
                // (A Voice server keeps them on this machine, whatever is set.)
                let apart = found
                    .as_ref()
                    .is_some_and(|f| f.elsewhere_health().is_some());
                let location = self.voice_recordings().store.location().filter(|_| !apart);
                VoiceRecordingsHealth {
                    store: s.store.to_owned(),
                    location: location.map(str::to_owned),
                    state: location.map(|id| {
                        let h = idn_storage::Storage::at(self.data_dir()).health(id);
                        h.state.as_str().to_owned()
                    }),
                    waiting: s.waiting,
                    waiting_bytes: s.waiting_bytes,
                    last_error: s.last_error,
                    uploaded: s.uploaded,
                    delete_failed: s.delete_failed,
                    delete_waiting: s.delete_waiting,
                }
            }),
            voice: found.as_ref().and_then(|f| f.health()),
            voice_elsewhere: found.as_ref().and_then(|f| f.elsewhere_health()),
            voice_error: self.voice_trouble(),
            voice_retry_at_ms: self.voice_retry_at_ms(),
            door: self.door_health(),
            refused: self.refused_health(),
        }
    }

    fn refused_health(&self) -> RefusedHealth {
        RefusedHealth {
            joins: self.0.joins.refused(),
            mqtt: self.0.broker.refused(),
            http: crate::link::http::http_refused() + self.0.upgraded.refused(),
        }
    }

    /// The inbox's depth at `now_ms`, in one read: items not yet acknowledged, the age of
    /// the oldest, and the same for each machine with items waiting (the oldest first).
    pub(crate) fn inbox_depth(&self, now_ms: i64) -> io::Result<InboxDepth> {
        let age = |rec: &[u8]| {
            rec.get(64..72)
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map(|b| now_ms.saturating_sub(i64::from_le_bytes(b)).max(0))
        };
        let mut d = self.0.store.read(|r| {
            let waiting = r.len(INBOX)?;
            let oldest_age_ms = r.first(INBOX)?.and_then(|(_, rec)| age(rec.as_slice()));
            // Each machine's count, kept with the inbox (`inbox_items/<fp>`).
            let mut counted: Vec<(String, u64)> = Vec::new();
            r.scan(COUNTS, "inbox_items/".."inbox_items0", false, |k, n| {
                if let Some(fp) = k.strip_prefix("inbox_items/")
                    && n > 0
                {
                    counted.push((fp.to_owned(), n));
                }
                Ok(true)
            })?;
            let mut machines = Vec::with_capacity(counted.len());
            for (fp, n) in counted {
                let bytes = r
                    .get(COUNTS, format!("inbox_bytes/{fp}").as_str())?
                    .unwrap_or(0);
                let (lo, hi) = (inbox_by_key(&fp, 0), inbox_by_key(&fp, u64::MAX));
                let first = r.range(INBOX_BY, lo.as_slice()..=hi.as_slice(), 1)?;
                let oldest = match first.first() {
                    Some((k, _)) => match k
                        .get(k.len().saturating_sub(8)..)
                        .and_then(|b| <[u8; 8]>::try_from(b).ok())
                    {
                        Some(seq) => r
                            .get(INBOX, &u64::from_be_bytes(seq))?
                            .and_then(|rec| age(rec.as_slice())),
                        None => None,
                    },
                    None => None,
                };
                let name = r
                    .get(MACHINES, fp.as_str())?
                    .and_then(|b| serde_json::from_slice::<Machine>(&b).ok())
                    .map(|m| m.name);
                machines.push(InboxMachine {
                    fingerprint: fp,
                    name,
                    waiting: n,
                    bytes,
                    oldest_age_ms: oldest,
                });
            }
            Ok(InboxDepth {
                waiting,
                oldest_age_ms,
                machines,
            })
        })?;
        d.machines
            .sort_by_key(|m| std::cmp::Reverse(m.oldest_age_ms));
        Ok(d)
    }
}

/// The inbox's depth ([`SiteManager::inbox_depth`]).
pub(crate) struct InboxDepth {
    pub waiting: u64,
    /// The oldest item's age (ms); `None`: none waiting.
    pub oldest_age_ms: Option<i64>,
    pub machines: Vec<InboxMachine>,
}

/// One machine's items waiting in the inbox, as `GET /api/health` lists them.
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct InboxMachine {
    pub fingerprint: String,
    /// Its name on the link; `None` without a record.
    pub name: Option<String>,
    /// Items not yet acknowledged.
    pub waiting: u64,
    /// Their size in the inbox, in bytes.
    pub bytes: u64,
    /// The age of its oldest (ms).
    pub oldest_age_ms: Option<i64>,
}

/// What `GET /api/health` answers (the napi binding's `Health`, held to its index.d.ts
/// by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Health {
    pub ok: bool,
    pub version: &'static str,
    pub sidecar: bool,
    pub stopping: bool,
    /// How the Site Manager's store does.
    pub store: StoreHealth,
    pub revocations_first: bool,
    pub revocations_applied: bool,
    pub machines: usize,
    pub online: usize,
    pub inbox_waiting: Option<u64>,
    /// The age of the oldest item waiting (ms); `None`: none waiting, or the inbox
    /// couldn't be read.
    pub inbox_oldest_age_ms: Option<i64>,
    /// Each machine with items waiting, the one whose oldest is oldest first.
    pub inbox_by_machine: Vec<InboxMachine>,
    pub stream_connected: bool,
    /// Voice's live notices the stream's reader lost (it fell behind), since the start.
    pub voice_notices_dropped: u64,
    /// Where Voice's recordings are kept and how sending them is going; `None` while
    /// Voice isn't running.
    pub voice_recordings: Option<VoiceRecordingsHealth>,
    /// How Voice keeps its messages, entries and settings, and what is wrong with them;
    /// `None` while Voice isn't running.
    pub voice: Option<VoiceHealth>,
    /// Voice in a program of its own: whether that one is heard; `None`: it runs here, or
    /// wasn't asked for.
    pub voice_elsewhere: Option<VoiceElsewhere>,
    /// What is wrong with the Voice asked for now: `not_started`, or (both tried again until
    /// they are there) `https_off`, it runs without the HTTPS port asked for, or `link_off`,
    /// without IDN's link; `voice_away`: in a program of its own, which was there once and
    /// isn't heard now; `None`: nothing, or it wasn't asked for.
    pub voice_error: Option<&'static str>,
    /// With `not_started`: when Voice is tried again (ms); `None`: the try is under way, or
    /// it isn't tried again (a wrong setting, a damaged database: the log says which).
    pub voice_retry_at_ms: Option<u64>,
    /// The QUIC door; `None` while QUIC is off.
    pub door: Option<DoorHealth>,
    /// Connections refused for want of room before anyone had vouched for them.
    pub refused: RefusedHealth,
}

/// What was refused for want of room ([`Health::refused`]; the napi binding's
/// `RefusedHealth`, held to its index.d.ts by `crate::dts`): counted, not logged one by one.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RefusedHealth {
    /// Machines joining with a token, since the start.
    pub joins: u64,
    /// MQTT clients not logged in yet, since the start.
    pub mqtt: u64,
    /// Connections to the link's HTTP port, for every site of the process, since it started;
    /// and this site's WebSockets there whose TLS inside wasn't done.
    pub http: u64,
}

/// The Site Manager's store in the health ([`Health::store`]; the napi binding's
/// `StoreHealth`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct StoreHealth {
    /// Since when its database, or the MQTT broker's, doesn't work (ms): it gives no answer,
    /// or reads or writes fail (a full disk); `None` while nothing fails.
    pub failing_since_ms: Option<i64>,
    /// Since when the database's copy of the state folder isn't whole (ms; Postgres);
    /// `None` while it is, and always on redb.
    pub files_behind_since_ms: Option<i64>,
    /// How many files are known to be missing there, or older; 0 with the one before set:
    /// the folder couldn't be compared.
    pub files_behind: u64,
}

/// The QUIC door in the health (the napi binding's `DoorHealth`, held to its index.d.ts by
/// `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DoorHealth {
    /// A door several sites in the process share.
    pub shared: bool,
    /// The address its socket is bound to.
    pub addr: String,
    /// The QUIC addresses machines are offered now, in the order they try them.
    pub public: Vec<String>,
    /// Its address as STUN last saw it (IPv4 first); `None`: none learned.
    pub learned: Option<String>,
    /// What the door turned away.
    pub turned_away: DoorTurnedAway,
}

/// What a door turned away ([`DoorHealth::turned_away`]; the napi binding's
/// `DoorTurnedAway`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DoorTurnedAway {
    /// This site's connections closed as busy (its handshakes at their most), since the
    /// door opened.
    pub busy: u64,
    /// Handshakes on the whole door that named a site it doesn't serve.
    pub unknown_site: u64,
    /// Connections on the whole door refused before their handshake: no place for them, in
    /// all or for their address.
    pub refused: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The health's inbox depth: items waiting and the oldest's age, for the whole inbox
    /// and for each machine, the machine whose oldest is oldest first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_tells_the_inbox_depth_by_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-inbox-depth");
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
        let empty = sm.inbox_depth(10_000).unwrap();
        assert_eq!((empty.waiting, empty.oldest_age_ms), (0, None));
        assert!(empty.machines.is_empty());
        let (a, b) = ("aa".repeat(32), "bb".repeat(32));
        // (seq, machine, arrived at ms)
        let items = [(1u64, &a, 4_000i64), (2, &b, 1_000), (3, &a, 6_000)];
        sm.0.store
            .write(|w| {
                for (seq, fp, at) in items {
                    let mut rec = fp.as_bytes().to_vec();
                    rec.extend_from_slice(&at.to_le_bytes());
                    rec.extend_from_slice(b"item");
                    w.insert(INBOX, &seq, rec.as_slice())?;
                    inbox_by_put(w, seq, &rec)?;
                }
                Ok(())
            })
            .unwrap();
        let depth = sm.inbox_depth(10_000).unwrap();
        assert_eq!(depth.waiting, 3);
        // Item 1 is first in the inbox; item 2 arrived earlier but came in second.
        assert_eq!(depth.oldest_age_ms, Some(6_000));
        let by: Vec<(&str, u64, Option<i64>)> = depth
            .machines
            .iter()
            .map(|m| (m.fingerprint.as_str(), m.waiting, m.oldest_age_ms))
            .collect();
        assert_eq!(
            by,
            vec![(b.as_str(), 1, Some(9_000)), (a.as_str(), 2, Some(6_000))]
        );
        assert!(
            depth
                .machines
                .iter()
                .all(|m| m.bytes > 0 && m.name.is_none())
        );
        let h = sm.health();
        assert_eq!(h["inbox_waiting"], 3);
        assert!(h["inbox_oldest_age_ms"].as_i64().is_some());
        assert_eq!(h["inbox_by_machine"].as_array().map(Vec::len), Some(2));
        assert!(h["store"]["failing_since_ms"].is_null());
        assert_eq!(sm.health_soon().await.unwrap()["inbox_waiting"], 3);
        // Not read in time: the last one read, with what is known without the database.
        let mut last = h.clone();
        last["ok"] = false.into();
        last["store"] = serde_json::Value::Null;
        assert_eq!(sm.health_before(Some(last)), h);
        // None read yet: every field is there all the same.
        let none = sm.health_before(None);
        let fields = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(fields(&none), fields(&h));
        assert_eq!(none["ok"], true);
        assert!(none["inbox_waiting"].is_null());
        sm.shutdown().await;
    }
}
