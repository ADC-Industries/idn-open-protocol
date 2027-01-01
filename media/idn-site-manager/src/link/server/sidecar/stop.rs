//! A clean stop: no new links, what was stored settled, every machine's link closed, the
//! journal's queue and the state folder's last changes written, and what tells when the
//! Site Manager and its databases have closed.

use super::*;

/// The most a stop waits for a store commit to finish, each of its two times.
const SETTLE_WITHIN: Duration = Duration::from_millis(1500);
/// The most a stop waits to give back the router's forward (beside the settling).
const STOP_UNMAP_WITHIN: Duration = Duration::from_secs(1);
/// How long a stop waits for Voice to end.
const STOP_VOICE_WITHIN: Duration = Duration::from_secs(2);
/// The most a stop waits for one answer of a Postgres database: less than Voice has, so
/// that what Voice couldn't write is in its folder by then.
const STOP_STORE_ANSWER: Duration = Duration::from_secs(1);
/// The most a stop waits for the closed links' `Offline` events and the journal's queue
/// to be written (they were dropped), and how often it looks.
const JOURNAL_DRAIN_WITHIN: Duration = Duration::from_secs(1);
const JOURNAL_DRAIN_EVERY: Duration = Duration::from_millis(10);
/// By when, from a stop's beginning, the state folder's last changes are in the store (on
/// Postgres): inside the 4 s its callers give the whole stop, so what wasn't sent is said
/// before they cut it. The steps before wait no longer than this either.
const STOP_FILES_BY: Duration = Duration::from_millis(3500);
/// How long after that the last sync's own word is waited for (it ends by itself at the
/// file it is at; not when the database doesn't answer).
const STOP_FILES_WORD: Duration = Duration::from_millis(200);

/// Tells when a Site Manager has closed: every handle to it dropped, and every database
/// it opened in its folder (its store, its broker's, Voice's) closed to the end, so a
/// start on the same folder right after opens them and has nothing to repair
/// ([`SiteManager::closed_probe`]).
pub struct Closed {
    sm: std::sync::Weak<Shared>,
    databases: Arc<Mutex<Vec<Watched>>>,
}

impl Closed {
    /// Whether the Site Manager and its databases are closed.
    pub fn is_closed(&self) -> bool {
        self.sm.strong_count() == 0 && self.databases.lock_ok().iter().all(|(_, p)| p.is_closed())
    }

    /// What is still open now, for the log.
    pub fn still_open(&self) -> StillOpen {
        // (The Site Manager first: its end lets go of its databases.)
        let site_manager = self.sm.strong_count() > 0;
        let mut databases = Vec::new();
        for (name, p) in self.databases.lock_ok().iter() {
            // (Voice's is watched once for each time it started.)
            if !p.is_closed() && !databases.contains(name) {
                databases.push(*name);
            }
        }
        StillOpen {
            site_manager,
            databases,
        }
    }
}

/// What of a Site Manager hadn't closed ([`Closed::still_open`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StillOpen {
    /// Something still holds the Site Manager itself (a task or a call of its own).
    pub site_manager: bool,
    /// Its databases still open, by their short names (`site store`, `broker`, `Voice`).
    pub databases: Vec<&'static str>,
}

impl StillOpen {
    /// Whether nothing is: it has closed.
    pub fn is_none(&self) -> bool {
        !self.site_manager && self.databases.is_empty()
    }
}

impl std::fmt::Display for StillOpen {
    /// `the Site Manager itself; databases: site store, Voice`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let databases = self.databases.join(", ");
        match (self.site_manager, databases.as_str()) {
            (true, "") => f.write_str("the Site Manager itself"),
            (true, d) => write!(f, "the Site Manager itself; databases: {d}"),
            (false, "") => f.write_str("nothing"),
            (false, d) => write!(f, "databases: {d}"),
        }
    }
}

impl SiteManager {
    /// Called by the store holding its commit lock, before it commits: while stopping,
    /// every batch waiting is answered with an error and nothing more is committed (the
    /// machine sends them again once it is back; nothing it had acknowledged is lost).
    /// `true`: refused, the caller's own batch with them.
    pub(crate) fn refuse_store_while_stopping(&self) -> bool {
        if !self.stopping() {
            return false;
        }
        for (_, _, tx) in std::mem::take(&mut *self.0.store_waiting.lock_ok()) {
            let _ = tx.send(Err(idn_common::code::Code::NotRunning
                .io("the Site Manager is stopping; send it again once it is back")));
        }
        true
    }

    /// What tells the caller when this Site Manager (its database) has closed.
    pub fn closed_probe(&self) -> Closed {
        Closed {
            sm: Arc::downgrade(&self.0),
            databases: self.0.sidecar.databases.clone(),
        }
    }

    /// A database this Site Manager opened, watched by its [`Closed`]: a stop is closed
    /// only once that database is too. `name`: what the log calls it.
    pub(crate) fn watch_database(&self, name: &'static str, p: idn_store::Probe) {
        self.0.sidecar.databases.lock_ok().push((name, p));
    }

    /// Stops cleanly (SIGTERM): no new links or streams, the store's commit in progress
    /// finished and no other begun, every machine's link closed (each sends again what
    /// wasn't acknowledged once it is back), and the journal's events (their `Offline`
    /// too) written, 1 s at most. Then, with everything that writes files finished (Voice's
    /// recordings), what changed in the state folder is sent to the store it opened a last
    /// time (on Postgres). The caller then stops its HTTP server. Within 4 s (two settles of
    /// 1.5 s at most, the rest until 3.5 s from the beginning): the router's
    /// forward of the QUIC port is given back meanwhile, in 1 s at most (idn-link.md §L.4.4), so it
    /// never cuts the links' close or the store settling short.
    ///
    /// Whether the store has the folder's files as they are now: `false` (said in the log)
    /// when they couldn't be sent, or not in that time. `true` where the folder is the store
    /// (redb) or the store is the host's, which sends them itself.
    pub async fn shutdown(&self) -> bool {
        let files_by = std::time::Instant::now() + STOP_FILES_BY;
        let left = || files_by.saturating_duration_since(std::time::Instant::now());
        self.0.life.stopping.store(true, Ordering::Relaxed);
        // The databases it opened itself close by then (a host's own aren't its to close).
        if self.0.store_kept.lock_ok().is_some() {
            self.0.store.closing(files_by, STOP_STORE_ANSWER);
            self.broker().store_closing(files_by, STOP_STORE_ANSWER);
        }
        // The port mapping's keeper woken, to see the stop (a door of its own: a shared
        // door's is the process's), and the held commands' waits.
        if let Some(p) = self.own_port() {
            p.stop();
        }
        self.0.commands_let_go.notify_waiters();
        let settle = async {
            // The stream told to end.
            if let Some(tx) = self.0.sidecar.stream.lock_ok().take() {
                let _ = tx.send(());
            }
            // A commit in progress finishes (the lock is held while one runs); from now on
            // the store refuses batches (`refuse_store_while_stopping`), and only what was
            // stored was acknowledged.
            self.store_settled().await;
            let links: Vec<Link> = self
                .0
                .online
                .lock_ok()
                .values()
                .map(|(l, _, _)| l.clone())
                .collect();
            for l in &links {
                l.close("the Site Manager is stopping");
            }
            // And once more after the links closed: a batch read off a link meanwhile is
            // answered (refused) before the caller goes on to close the database.
            self.store_settled().await;
            links.len()
        };
        let ((), closed) = tokio::join!(self.release_port_mapping(STOP_UNMAP_WITHIN), settle);
        // Voice stopped with the rest, so its store is let go before this returns: ended
        // on a thread of its own (its runtime can't end on one of this runtime's).
        let voice = self.0.voice.lock_ok().take();
        let mut voice_ended = true;
        if voice.is_none() {
            // (Nobody waits for an answer any more, without Voice either.)
            self.data_forget();
        }
        if let Some(v) = voice {
            self.set_voice_found(None);
            v.data_off();
            self.data_forget();
            if let Some(s) = crate::files::voice_store_of(&self.0.cfg.data_dir.join("voice")) {
                s.closing(files_by, STOP_STORE_ANSWER);
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                drop(v);
                let _ = tx.send(());
            });
            voice_ended = tokio::time::timeout(STOP_VOICE_WITHIN.min(left()), rx)
                .await
                .is_ok();
            if !voice_ended {
                self.log(
                    "site manager: stopping: Voice hadn't ended in its time: it goes on ending \
                     by itself, its database open until then",
                );
            }
        }
        // The closed links' `Offline` and every event still queued written to the journal
        // before its task ends: the application's stream resumes from it.
        self.journal_drained(JOURNAL_DRAIN_WITHIN.min(left())).await;
        // The audit's lines waiting committed and its writer closed (off the runtime's
        // workers): a line written from now on goes to the folder's file, not lost when
        // the program ends.
        let me = self.clone();
        let audit_closed = tokio::time::timeout(
            left(),
            tokio::task::spawn_blocking(move || me.audit_close()),
        )
        .await;
        if !matches!(audit_closed, Ok(Ok(true))) {
            self.log(
                "site manager: stopping: the audit hadn't closed in its time: its writer goes \
                 on by itself, the site's database open until then",
            );
        }
        // Its tasks for its life ended and the QUIC endpoint closed: nothing holds it
        // but its callers (a tenant removed lets go of its UDP port and its database).
        self.end_tasks();
        let files_sent = self.files_sent_last(files_by, voice_ended).await;
        // The store it opened for its folder no longer registered (one it was given is
        // its host's, let go by the host): a stop cut short lets it go as the Site
        // Manager itself is dropped.
        drop(self.0.store_kept.lock_ok().take());
        self.log(&format!(
            "site manager: stopping; {closed} machine links closed"
        ));
        files_sent
    }

    /// The last of what changed in the state folder sent to the store by `until`, when this
    /// Site Manager opened it and it keeps the folder's files; whether all of it was, and
    /// said once when not. On a thread of its own: a database that doesn't answer holds up
    /// that thread (and the store with it), not the stop.
    async fn files_sent_last(&self, until: std::time::Instant, voice_ended: bool) -> bool {
        // (Not registered any more: stopped before.)
        if !self.0.store.is_postgres() || self.0.store_kept.lock_ok().is_none() {
            return true;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (dir, store) = (self.0.cfg.data_dir.clone(), self.0.store.clone());
        let started = std::thread::Builder::new()
            .name("idn-sm-files".into())
            .spawn(move || {
                let sent = store.files_sync_last(&dir, until);
                // (Let go before the word is given: the stop goes on to close it.)
                drop(store);
                let _ = tx.send(sent);
            });
        let word = until.saturating_duration_since(std::time::Instant::now()) + STOP_FILES_WORD;
        let sent = match started {
            Err(e) => Err(e),
            Ok(_) => match tokio::time::timeout(word, rx).await {
                Ok(Ok(sent)) => sent,
                Ok(Err(_)) => Err(idn_common::err::other("the sync ended without a word")),
                Err(_) => Err(idn_common::err::other(
                    "the database hasn't answered in time",
                )),
            },
        };
        match sent {
            Ok(_) if voice_ended => true,
            Ok(_) => {
                self.log(
                    "site manager: stopping: Voice hadn't ended when the state folder's last \
                     changes were sent to the store: its last recordings may be missing there",
                );
                false
            }
            Err(e) => {
                self.log(&crate::files::not_sent(&e));
                false
            }
        }
    }

    /// Waits (`within` at most) until every machine link has ended (its `Offline` said)
    /// and the journal's task has written every event queued for it.
    async fn journal_drained(&self, within: Duration) {
        let life = &self.0.life;
        let until = tokio::time::Instant::now() + within;
        while life.links_running.load(Ordering::Relaxed) > 0
            || life.journal_queued.load(Ordering::Relaxed) > 0
        {
            if tokio::time::Instant::now() >= until {
                self.log(
                    "site manager: stopping; the journal's last events not all written in time",
                );
                return;
            }
            tokio::time::sleep(JOURNAL_DRAIN_EVERY).await;
        }
    }

    /// Waits (`SETTLE_WITHIN` at most) until no store commit runs.
    async fn store_settled(&self) {
        let me = self.clone();
        let _ = tokio::time::timeout(
            SETTLE_WITHIN,
            tokio::task::spawn_blocking(move || drop(me.0.store_committing.lock_ok())),
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "postgres")]
    use super::super::tests::on_postgres;
    use super::*;

    /// What is still open is named: each database by its short name, once, and the Site
    /// Manager itself while something holds it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_a_stop_left_open_is_named() {
        let d = idn_common::testing::TempDir::new("idn-sm-still-open");
        let open = |file: &str| idn_store::Store::open_redb(&d.join(file)).unwrap();
        let (broker, voice, voice_again) = (open("a.redb"), open("b.redb"), open("c.redb"));
        let watched = [
            ("broker", broker.probe()),
            ("Voice", voice.probe()),
            ("Voice", voice_again.probe()),
        ];
        let closed = Closed {
            sm: std::sync::Weak::new(),
            databases: Arc::new(Mutex::new(watched.to_vec())),
        };
        assert_eq!(closed.still_open().to_string(), "databases: broker, Voice");
        drop((broker, voice));
        assert_eq!(closed.still_open().databases, ["Voice"]);
        assert!(!closed.is_closed() && !closed.still_open().is_none());
        drop(voice_again);
        assert!(closed.is_closed() && closed.still_open().is_none());

        // A running one: itself, and the databases it opened.
        let folder = idn_common::testing::TempDir::new("idn-sm-still-open-site");
        let sm = SiteManager::start(Config {
            data_dir: folder.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let mut still = sm.closed_probe().still_open();
        still.databases.sort_unstable();
        assert_eq!(
            still.to_string(),
            "the Site Manager itself; databases: broker, site store"
        );
        sm.shutdown().await;
    }

    /// Events queued for the journal as a stop begins (the closed links' `Offline`) are
    /// written before its task ends (the task was ended with them queued).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_writes_the_journals_queue_first() {
        let d = idn_common::testing::TempDir::new("idn-sm-stop-journal");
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
        let from = sm.journal_last().unwrap();
        let fps: Vec<String> = (0..20u32).map(|i| format!("{i:064x}")).collect();
        // (An `offline` is told only of a machine that was `online`.)
        for fp in &fps {
            sm.emit(Event::Online(fp.clone()));
            sm.emit(Event::Offline(fp.clone()));
        }
        sm.shutdown().await;
        let written = sm.journal_after(from, 100).unwrap();
        let offline: Vec<&str> = written
            .iter()
            .filter(|e| e["event"] == "offline")
            .filter_map(|e| e["fingerprint"].as_str())
            .collect();
        assert_eq!(offline, fps, "every one written, in order");
    }

    /// A file finished just before the stop is whole in the store after it: a start on an
    /// empty folder has it, though no sync came between.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_finished_just_before_the_stop_is_in_the_store() {
        let d = idn_common::testing::TempDir::new("idn-sm-stop-files");
        let Some((sm, cfg)) = on_postgres(d.path()).await else {
            return;
        };
        let file = d.join("voice/rec/1.vfr");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"half").unwrap();
        // (A sync that caught it half written.)
        sm.files_changed();
        std::fs::write(&file, b"half and half, whole").unwrap();
        assert!(sm.shutdown().await);
        let probe = sm.closed_probe();
        drop(sm);
        tokio::task::spawn_blocking(move || {
            idn_common::testing::wait_for("the store closed", Duration::from_secs(10), || {
                probe.is_closed()
            });
            let s = idn_store::Store::open_postgres(&cfg).unwrap();
            let empty = idn_common::testing::TempDir::new("idn-sm-stop-files-new");
            s.files_start(empty.path()).unwrap();
            let got = std::fs::read(empty.join("voice/rec/1.vfr")).unwrap();
            let _ = s.drop_schema();
            assert_eq!(got, b"half and half, whole");
        })
        .await
        .unwrap();
    }

    /// The store gone at the stop, or taking nothing: the stop says the files weren't sent,
    /// within its time.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_with_the_store_gone_or_stuck_says_so_in_time() {
        let most = Duration::from_secs(4);
        let d = idn_common::testing::TempDir::new("idn-sm-stop-gone");
        let Some((sm, _)) = on_postgres(d.path()).await else {
            return;
        };
        sm.0.store.drop_schema().unwrap();
        let sent = tokio::time::timeout(most, sm.shutdown()).await;
        assert_eq!(sent.ok(), Some(false), "gone");
        drop(sm);

        let d = idn_common::testing::TempDir::new("idn-sm-stop-stuck");
        let (sm, _) = on_postgres(d.path()).await.unwrap();
        // Its one writer held by a write that doesn't end.
        let store = sm.0.store.clone();
        let (held, is_held) = std::sync::mpsc::channel::<()>();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let holding = std::thread::spawn(move || {
            // (Given up as the store closes: its answer comes too late.)
            let _ = store.write(|_| {
                held.send(()).unwrap();
                let _ = gone.recv();
                Ok(())
            });
            let _ = store.drop_schema();
        });
        is_held.recv().unwrap();
        let sent = tokio::time::timeout(most, sm.shutdown()).await;
        go.send(()).unwrap();
        tokio::task::spawn_blocking(move || holding.join().unwrap())
            .await
            .unwrap();
        assert_eq!(sent.ok(), Some(false), "stuck");
    }

    /// The next message of type `t` on Voice's socket `ws` (others passed over).
    fn voice_message(
        ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
        t: &str,
    ) -> serde_json::Value {
        loop {
            match ws.read() {
                Ok(tungstenite::Message::Text(m)) => {
                    let v: serde_json::Value = serde_json::from_str(m.as_str()).unwrap_or_default();
                    if v["t"] == t {
                        return v;
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("no {t} on Voice's socket: {e}"),
            }
        }
    }

    /// Stopped as an application's endpoint stops it (the engine's stop, its HTTP
    /// server's, then its runtime) while Voice's WebSocket sessions are still connected
    /// and in a channel: once the probe says closed, every database in the folder (the
    /// store, the broker's, Voice's) opens again at once, round after round.
    #[test]
    fn the_databases_open_again_at_once_after_a_stop_with_voice_sessions_connected() {
        use serde_json::{Value, json};
        use tungstenite::client::IntoClientRequest as _;
        const KEY: &str = "test-key";
        let d = idn_common::testing::TempDir::new("idn-sm-reopen-voice");
        for round in 0..20 {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let sm = rt
                .block_on(SiteManager::start(Config {
                    data_dir: d.path().to_owned(),
                    endpoint: Some(SidecarOptions {
                        revocations_first: false,
                        voice: true,
                        voice_elsewhere: false,
                        messaging: None,
                        voice_https: Some(None),
                    }),
                    off_site: OffSite {
                        stun: Vec::new(),
                        ..Default::default()
                    },
                    ..Default::default()
                }))
                .unwrap_or_else(|e| panic!("round {round}: the start: {e}"));
            let probe = sm.closed_probe();
            let (stop_http, served, port) = rt.block_on(async {
                let api = crate::link::http::router_opts(
                    sm.clone(),
                    KEY.into(),
                    crate::link::http::RouterOptions {
                        voice: true,
                        voice_routes: None,
                        trust: idn_web::TrustedProxies::default(),
                    },
                );
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = l.local_addr().unwrap().port();
                let (stop, served) = crate::link::http::serve(l, api);
                (stop, served, port)
            });
            // A channel guests may join, made by the application.
            let name = format!("Crew{round}");
            let body = json!({"name": name, "kind": "walkie", "access": "guest"}).to_string();
            let (st, out) = idn_web::httpc::request(
                "POST",
                &format!("http://127.0.0.1:{port}/voice/api/channels"),
                &[
                    ("Authorization".into(), format!("Bearer {KEY}")),
                    ("Content-Type".into(), "application/json".into()),
                ],
                Some(body.as_bytes()),
                false,
                Duration::from_secs(10),
            )
            .unwrap();
            let made: Value = serde_json::from_slice(&out).unwrap_or_default();
            assert_eq!(st, 200, "round {round}: the channel: {made}");
            let channel = made["id"].as_u64().expect("the channel's id");
            // Two sessions connected and in the channel, left open across the stop.
            let sockets: Vec<_> = ["Ann", "Bob"]
                .into_iter()
                .map(|name| {
                    let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    let req = format!("ws://127.0.0.1:{port}/voice/ws?guest={name}")
                        .into_client_request()
                        .unwrap();
                    let (mut ws, _) = tungstenite::client(req, tcp).expect("Voice's socket opens");
                    voice_message(&mut ws, "hello");
                    ws.send(tungstenite::Message::text(
                        json!({"t": "join", "channel": channel}).to_string(),
                    ))
                    .unwrap();
                    voice_message(&mut ws, "joined");
                    ws
                })
                .collect();
            // The endpoint's close: the engine's stop and its HTTP server's, 4 s each at
            // most, then its runtime (1 s), then the probe (0.5 s here; a close waits for it
            // until 9 s from its beginning).
            rt.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_secs(4), sm.shutdown()).await;
                let _ = stop_http.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(4), served).await;
                drop(sm);
            });
            rt.shutdown_timeout(Duration::from_secs(1));
            let until = std::time::Instant::now() + Duration::from_millis(500);
            while !probe.is_closed() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(probe.is_closed(), "round {round}: not closed in time");
            // At once: every database the next start opens is free.
            for file in ["site.redb", "mqtt.redb", "voice/voice.redb"] {
                if let Err(e) = idn_store::Store::open_redb(&d.join(file)) {
                    panic!("round {round}: {file} still held after the probe said closed: {e}");
                }
            }
            drop(sockets);
        }
    }
}
