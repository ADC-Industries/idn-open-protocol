//! Starting the Site Manager, and the tasks kept for its life.

use super::*;

impl SiteManager {
    /// Opens the volume (creating the site CA on first start) and starts listening on
    /// QUIC; the WebSocket side is [`SiteManager::router`], served by the caller's HTTP
    /// server. The settings are checked first ([`Config::check`]): one out of range is
    /// refused, named.
    pub async fn start(cfg: Config) -> io::Result<SiteManager> {
        SiteManager::start_with(cfg, HostParts::default()).await
    }

    /// [`start`](Self::start) as the link part of a full Site Manager ([`crate::host`]):
    /// its site authority, store, users, event log and update manager given in `parts`.
    pub(crate) async fn start_with(mut cfg: Config, parts: HostParts) -> io::Result<SiteManager> {
        cfg.check()?;
        cfg.off_site.quic_public = machine_links::quic_public_checked(&cfg.off_site.quic_public)?;
        // A link part of a full Site Manager: that one follows the command line, and
        // already took what it left at its start.
        let part_of_host = parts.authority.is_some();
        let (store, backend, opened_here) = open_store(&cfg, parts.store)?;
        // What the site CA and other libraries write in the folder on their own reaches
        // the store within this long; the Site Manager's own writes are sent at once
        // (`files_changed`). (The Site Manager that opened it set this up already.)
        // And the store registered for the folder, as the Site Manager this is part of
        // registers the one it opened: the writes of users, machines, tokens and keys
        // reach it at once (`crate::files::changed`), not at the next sync. Let go if the
        // start fails (the guard dropped) or when it stops (`shutdown`).
        let store_kept = opened_here.then(|| {
            store.files_sync_every(cfg.data_dir.clone(), Duration::from_secs(30));
            crate::files::keep_store(&cfg.data_dir, &store, cfg.log_name.clone())
        });
        // The site's one settings store (E6, §SM.5.4), and the authority's options in it:
        // one opened here from its first moment; one given (the Site Manager's, already
        // there) kept there from now on.
        let settings = crate::site_settings::SiteSettings::open(&store)?;
        let authority = authority_at_start(&cfg, parts.authority, &store, &settings)?;
        // The site password changed while it was stopped (the `admin-password` command, a
        // file put in place): the administrator's tokens withdrawn now, as after any change
        // (§SM.3.5). (The Site Manager this is part of did so already.)
        if !part_of_host {
            take_command_line_at_start(&cfg, &authority, &store);
        }
        let (saved, offers) = link_state_at_start(&cfg, &store)?;
        let streams = streams::State::load(&store, &cfg)?;
        let tls = Arc::new(idn_link::tls::server_config(
            &authority.server_creds(),
            &authority.ca_der(),
        )?);
        let (events, _) = broadcast::channel(1024);
        let (broker, hooks, journal, broker_db) =
            broker_at_start(&cfg, parts.journal, &store, &backend)?;
        // The machines' alerts into the event log. (The Site Manager this is part of did so.)
        if !part_of_host {
            journal.take_alerts(&authority);
        }
        let topics = match parts.topics {
            Some(t) => t,
            None => crate::topics::Topics::open(&store)?,
        };
        topics.take_published(&broker)?;
        // The databases opened here, watched by `closed_probe` (a store given is the
        // host's, closed by it).
        let site_db = opened_here.then(|| store.probe());
        let updates = parts.updates.unwrap_or_else(|| {
            crate::updates::Updates::new(
                &cfg.data_dir,
                authority.clone(),
                store.clone(),
                cfg.log_name.clone(),
            )
        });
        let reach = reach_at_start(&cfg, &saved);
        let users = parts.users.unwrap_or_else(|| {
            Arc::new(crate::users::Users::new(
                &cfg.data_dir,
                cfg.log_name.clone(),
            ))
        });
        let audit_writer = users_audit::AuditWriter::new(users.audit_file(), cfg.log_name.clone());
        let sm = SiteManager(Arc::new(Shared {
            cfg: cfg.clone(),
            authority,
            tls,
            store,
            backend,
            settings,
            link_settings: Mutex::new(saved.clone()),
            update_offers: Mutex::new(offers),
            users,
            audit_writer,
            key_used: Mutex::new(None),
            user_changed: Mutex::new(None),
            copies_told: Mutex::new(None),
            ddns: Arc::new(Mutex::new(None)),
            tunnel: Arc::new(Mutex::new(None)),
            tunnel_url: Mutex::new(None),
            rt: tokio::runtime::Handle::current(),
            topics,
            new_records: Mutex::new(()),
            keys_noted: Default::default(),
            enrolling: Mutex::new(std::collections::HashSet::new()),
            unlinked: Mutex::new(None),
            online: Mutex::new(HashMap::new()),
            settings_owed: Mutex::new(HashMap::new()),
            settings_one: Mutex::new(HashMap::new()),
            sides: Mutex::new(None),
            records_gen: std::sync::atomic::AtomicU64::new(0),
            events,
            broker,
            journal,
            updates,
            commands_let_go: tokio::sync::Notify::new(),
            answers: Mutex::new(HashMap::new()),
            limits: Default::default(),
            rescan: tokio::sync::Notify::new(),
            store_waiting: Mutex::new(Vec::new()),
            store_committing: Mutex::new(()),
            downlink: Mutex::new(HashMap::new()),
            down_tries: Mutex::new(HashMap::new()),
            dead_pruned: Mutex::new(None),
            screens: Mutex::new(HashMap::new()),
            hold_days: std::sync::atomic::AtomicU32::new(saved.hold_days),
            voice: Mutex::new(None),
            voice_found: Mutex::new(None),
            voice_off: Mutex::new(None),
            tasks: Mutex::new(Vec::new()),
            door: Mutex::new(None),
            quic: Mutex::new(None),
            port: Mutex::new(None),
            reach: Mutex::new(reach),
            offers: tokio::sync::watch::channel(0).0,
            punched: Mutex::new(HashMap::new()),
            direct_asks: Mutex::new(HashMap::new()),
            site_media_now: tokio::sync::Notify::new(),
            ddns_task: Mutex::new(None),
            tunnel_task: Mutex::new(None),
            gateway: Mutex::default(),
            files: files::State::new(&cfg),
            streams,
            life: Life::new(),
            per_address: per_address::PerAddress::new(cfg.link.per_address, cfg.link.ipv6_block),
            joins: idn_web::shares::Shares::new(enrol::JOINS, enrol::JOINS_PER_ADDRESS),
            upgraded: machine_links::upgraded_places(cfg.link.per_address),
            sidecar: sidecar::State::new(cfg.inbox.voice_notices),
            store_kept: Mutex::new(store_kept),
        }));
        // From here on a failed step ends what the start began (its tasks hold it, and
        // with it the store, the broker, DDNS and the tunnel); let go once started.
        let mut started = StartGuard(Some(sm.clone()));
        sm.watch_database("broker", broker_db);
        if let Some(p) = site_db {
            sm.watch_database("site store", p);
        }
        sm.wire_up_at_start();
        if let Some(addr) = cfg.listen.mqtt {
            sm.serve_mqtt_tcp(addr).await?;
        }
        sm.start_services(&cfg, hooks)?;
        sm.open_door(&cfg)?;
        // Remote sites' and off-site machines' media and trust over their links.
        sm.start_site_media()?;
        sm.keep_pruning();
        // A link-only Site Manager (a sidecar, a tenant) has no panel to follow what the
        // command line leaves while it runs (`admin-password`; `revoke-token` with the state
        // in Postgres): looked at every 5 s, as at its start, off the runtime's workers (a
        // file read and a look for another; in Postgres one query of the notes). (The
        // Site Manager this is part of looks itself.)
        if !part_of_host {
            sm.keep_following_command_line();
            // (So does its events thread, for the machines on the LAN too.)
            sm.keep_telling_who_isnt_back();
        }
        started.0 = None;
        Ok(sm)
    }

    /// The link's ways for updates and their audit, the store's audit, remote support
    /// and Node settings over the link, set up once the Site Manager is made.
    fn wire_up_at_start(&self) {
        // The site's one audit is the store's from now on (§SM.3.3).
        self.audit_into_store();
        // The link's way for updates, and the update manager's audit the link's (its
        // machine field).
        self.0
            .updates
            .set_link(Arc::new(updates::LinkWay(self.downgrade())));
        let w = self.downgrade();
        self.0.updates.set_audit(Arc::new(
            move |by: &str, fp: &str, action: &str, detail: serde_json::Value| {
                if let Some(sm) = w.upgrade() {
                    sm.audit(by, fp, action, detail);
                }
            },
        ));
        // Remote support to machines on the LAN with no link (§SM.10.7).
        self.take_node_traffic();
        // Settings for a Node on the link alone (its name, the site's values) go there.
        self.0.authority.set_node_link(Some(self.node_link()));
    }

    /// Every machine shown offline, and the tasks and services kept for the Site
    /// Manager's life started: delivery, the broker's hooks, held commands and
    /// settings sent again, announcements, DDNS and the tunnel.
    fn start_services(
        &self,
        cfg: &Config,
        hooks: tokio::sync::mpsc::UnboundedReceiver<Hook>,
    ) -> io::Result<()> {
        // Every machine is offline until it connects.
        for m in self.machines().unwrap_or_default() {
            self.publish_status(&m.fingerprint);
        }
        // The relays' machines written by name, found now: not at their first stream.
        self.pin_services();
        self.sidecar_start()?;
        self.limits_at_start();
        if self.sidecar().is_some() {
            self.compat_at_start();
        }
        // (Its tasks for its life are kept, to be ended by `shutdown`: each holds it, and
        // with it the store and the QUIC port, as long as it runs.)
        if cfg.endpoint.is_none() {
            self.keep_task(tokio::spawn(self.clone().deliver()));
        }
        self.keep_task(tokio::spawn(self.clone().hooks(hooks)));
        // Commands held when it stopped: on their way again (the machine's claim keeps
        // one from running twice).
        self.resume_commands();
        // Settings a machine didn't take, sent again while it is reached either way.
        self.keep_task(tokio::spawn(self.clone().retry_settings()));
        self.keep_task(tokio::spawn(self.clone().announce()));
        // Its names kept on its public address, and its tunnel with the address through it
        // given to machines (§SM.17): as set through the API, else the start settings.
        let (ddns, tunnel) = self.remote_at_start();
        self.run_ddns(ddns);
        self.run_tunnel(tunnel);
        Ok(())
    }

    /// The QUIC door opened (one of its own) or joined (a shared one), and the tasks that
    /// take its links started; a door of its own also keeps its public address and the
    /// router's mapping. Nothing while QUIC is off.
    fn open_door(&self, cfg: &Config) -> io::Result<()> {
        let (port, site) = match &cfg.door {
            Door::None => return Ok(()),
            Door::Own(addr) => {
                let door = Arc::new(idn_nat::door::Door::bind_soon(
                    *addr,
                    transport::door_limits(),
                )?);
                let r = self.0.reach.lock_ok().clone();
                let port = machine_links::Port::new(
                    door,
                    machine_links::PortSettings {
                        public: r.public,
                        stun: r.stun,
                        portmap: r.portmap,
                        gateway: cfg.off_site.portmap_gateway,
                        timings: self.link_timings(),
                        log_name: cfg.log_name.clone(),
                        shared: false,
                    },
                );
                // Its public address learned by STUN, for hole punching, and the router
                // asked to forward it when that is on (idn-link.md §L.4.4).
                port.start();
                (port, None)
            }
            Door::Shared(shared) => {
                let site = idn_link::tls::site_name_of(&self.0.authority.ca_der())?;
                (shared.port().clone(), Some(site))
            }
        };
        let door = port.door().clone();
        let (creds, ca) = (self.0.authority.server_creds(), self.0.authority.ca_der());
        let q = Arc::new(transport::QuicServer::on_door(
            door.clone(),
            creds,
            ca,
            site.clone(),
        ));
        // Kept first: a failed start ends them (`end_tasks`).
        *self.0.door.lock_ok() = Some(door);
        *self.0.quic.lock_ok() = Some(q.clone());
        *self.0.port.lock_ok() = Some(port.clone());
        let at = q.local_addr()?;
        self.log(&match &site {
            Some(site) => format!("site manager: on the shared door (QUIC) on UDP {at} as {site}"),
            None => format!("site manager: the door (QUIC) on UDP {at}"),
        });
        // What the door offers changed (a public address learned or mapped): each machine
        // on the WebSocket sent its offer again.
        let mut changes = port.changes();
        let offers = self.0.offers.clone();
        self.keep_task(tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                offers.send_modify(|n| *n += 1);
            }
        }));
        // Its links, each served by a task of this loop's: ended with it, so a Site Manager
        // that stops on a shared door lets go of its own connections there.
        let me = self.clone();
        self.keep_task(tokio::spawn(async move {
            let mut running = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    link = q.accept() => match link {
                        Some(link) => {
                            let me = me.clone();
                            running.spawn(async move { me.link(link).await });
                        }
                        None => break,
                    },
                    Some(_) = running.join_next(), if !running.is_empty() => {}
                }
            }
            // The door closed: the links on it are ending; each task ends with its own.
            while running.join_next().await.is_some() {}
        }));
        Ok(())
    }

    /// The hourly task that forgets old item ids, tokens and dead letters.
    fn keep_pruning(&self) {
        // Old item ids and tokens long run out forgotten every hour (off the runtime's
        // workers: each is a commit).
        let me = self.clone();
        self.keep_task(tokio::spawn(async move {
            loop {
                let m2 = me.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = m2.prune_seen();
                    let _ = m2.prune_tokens();
                    m2.files_let_sleep();
                    // (And dead letters past their age, should none be made meanwhile.)
                    if m2.dead_prune_due() {
                        m2.dead_prune_logged();
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }));
    }

    /// The task that looks every 5 s for what the command line left.
    fn keep_following_command_line(&self) {
        let me = self.clone();
        self.keep_task(tokio::spawn(async move {
            let name = me.log_name();
            let mut follow = crate::host::CommandLineFollow::new(name.clone());
            let mut behind = crate::files::BehindTold::default();
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let m2 = me.clone();
                (follow, behind) = tokio::task::spawn_blocking(move || {
                    follow.look(&m2.0.authority, &m2.0.cfg.data_dir, &m2.0.store);
                    behind.look(&m2.0.store, &m2.0.journal);
                    (follow, behind)
                })
                .await
                .unwrap_or_else(|_| {
                    let follow = crate::host::CommandLineFollow::new(name.clone());
                    (follow, Default::default())
                });
            }
        }));
    }

    /// A task that runs for the Site Manager's life, ended by [`shutdown`](Self::shutdown).
    pub(crate) fn keep_task<T>(&self, h: tokio::task::JoinHandle<T>) {
        self.0.tasks.lock_ok().push(h.abort_handle());
    }

    /// The tasks kept for its life ended and its QUIC endpoint closed (the last of a
    /// stop): what they held (the Site Manager, its store, the UDP port) let go.
    /// On a door several sites share, only its own service leaves it (its links' tasks
    /// ended, their connections closed with them); the door stays for the others.
    pub(crate) fn end_tasks(&self) {
        for t in std::mem::take(&mut *self.0.tasks.lock_ok()) {
            t.abort();
        }
        self.0.quic.lock_ok().take();
        self.0.door.lock_ok().take();
        if let Some(p) = self.0.port.lock_ok().take()
            && !p.shared
        {
            p.close();
        }
    }

    /// TCP for MQTT clients on `addr`, served by the site's broker for the Site Manager's
    /// life.
    pub(crate) async fn serve_mqtt_tcp(&self, addr: SocketAddr) -> io::Result<()> {
        let l = crate::ports::tcp_soon(addr).await?;
        self.log(&format!("site manager: MQTT on TCP {}", l.local_addr()?));
        // A container's: every client with a login (its loopback may be the host's).
        self.keep_task(tokio::spawn(crate::mqtt_site::accept(
            l,
            self.0.broker.clone(),
            false,
            self.log_name(),
        )));
        Ok(())
    }
}

/// The Site Manager's folder made and its store opened (or the one given taken), its
/// tables made and a restore's renewal done: the store, its backend, and whether it
/// was opened here.
fn open_store(cfg: &Config, given: Option<(Store, Backend)>) -> io::Result<(Store, Backend, bool)> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    updates::sweep_release_parts(&cfg.data_dir);
    // The store first: on Postgres it puts the state folder's files back (the site CA's
    // folder, the settings) before anything there is opened (idn-store.md §ST.6). The
    // Site Manager this is part of opened it already, before its site authority.
    let (store, backend, opened_here) = match given {
        Some((s, b)) => (s, b, false),
        None => {
            let backend = cfg.store.backend(
                &cfg.data_dir.join(crate::site_lists::STORE_FILE),
                cfg.log_name.as_deref(),
            )?;
            crate::restores::refuse_under_way(&cfg.data_dir)?;
            if let Some(file) = backend.redb_file() {
                crate::restores::refuse_lost_store(
                    file,
                    &cfg.data_dir,
                    &cfg.data_dir.join("authority"),
                )?;
            }
            let store = Store::open(&backend)?;
            crate::backups::sweep_half_made(&cfg.data_dir);
            // The folders the store's copy leaves out. (Which of Voice's recordings it has, Voice
            // says once it runs: until then every one stays, and is written back.)
            let mut left_out = cfg.voice_recordings.folders_left_out(&cfg.data_dir);
            if cfg.endpoint.as_ref().is_some_and(|e| e.voice_elsewhere) {
                // (Its own program's, which writes them while this one is away: an older copy
                // was put over them at each start.)
                left_out.push("voice".into());
            }
            store.files_skip(left_out);
            store.files_start(&cfg.data_dir)?;
            (store, backend, true)
        }
    };
    // A `site.redb` moved into Postgres by whoever opened the store: the Site Manager
    // this is part of did it (and said why not, when not) before its site authority
    // (`crate::host`); done here again, its "not moved" line came twice.
    if opened_here {
        sidecar::move_redb_into(&store, &cfg.data_dir)?;
    }
    store.write(|w| {
        w.create_table(TOKENS)?;
        w.create_table(MACHINES)?;
        w.create_table(LAN_TAGS)?;
        w.create_table(SEEN)?;
        w.create_table(SEEN_BY)?;
        w.create_table(INBOX)?;
        w.create_table(COUNTS)?;
        w.create_table(OUTBOUND)?;
        w.create_table(AUDIT)?;
        w.create_table(COMMANDS)?;
        w.create_table(DEAD)?;
        w.create_table(RECENT)?;
        w.create_table(RECENT_IDS)?;
        w.create_table(INBOX_TAGS)?;
        w.create_table(INBOX_BY)
    })?;
    // A restore from the command line cut off before its end: what follows it done now, as a
    // full Site Manager's start does.
    if opened_here && let Some(note) = crate::restores::pending_renewal(&cfg.data_dir)? {
        if !store.is_postgres() {
            crate::restores::forget_late_events(&cfg.data_dir)?;
            sidecar::renew_after_restore_store(&store, cfg.log_name.as_deref())?;
        }
        let say = |line: String| log_as(cfg.log_name.as_deref(), &format!("site manager: {line}"));
        crate::restores::finish(&cfg.data_dir, &note, true, &say);
    }
    // The application put a backup of the database back and marked it restored: what
    // a restore of a snapshot renews is renewed here too (a new stream id, unused
    // tokens voided, the backup's API keys and login tokens switched off; idn-store.md
    // §ST.10.3). The mark is cleared only once that is done: what fails is done again at
    // the next start. (A full Site Manager's own start does the last of it, and takes the
    // mark away: still there now, something of it failed, and its next start does it.)
    if store.restored()? {
        crate::restores::forget_late_events(&cfg.data_dir)?;
        sidecar::renew_after_restore_store(&store, cfg.log_name.as_deref())?;
        if opened_here {
            let say =
                |line: String| log_as(cfg.log_name.as_deref(), &format!("site manager: {line}"));
            crate::restores::finish_database(&store, &cfg.data_dir, true, &say);
        }
    }
    Ok((store, backend, opened_here))
}

/// The site authority: the one given, its options kept in `settings`, or one opened
/// here with its lists in the store.
fn authority_at_start(
    cfg: &Config,
    given: Option<Authority>,
    store: &Store,
    settings: &crate::site_settings::SiteSettings,
) -> io::Result<Authority> {
    let authority = match given {
        Some(a) => {
            a.keep_options_in(Arc::new(settings.clone()))?;
            a
        }
        None => {
            let dir = cfg.data_dir.join("authority");
            std::fs::create_dir_all(&dir)?;
            // Its lists in the store too.
            let lists = crate::site_lists::SiteLists::open(store, &dir, cfg.log_name.as_deref())?;
            Authority::open_with_stores(
                AuthorityConfig {
                    state_dir: dir,
                    passphrase: None,
                },
                Arc::new(settings.clone()),
                lists,
            )?
        }
    };
    Ok(authority)
}

/// What the command line left while it was stopped (a password note, a restore's
/// logins, tokens to revoke) taken now, before anything is served.
fn take_command_line_at_start(cfg: &Config, authority: &Authority, store: &Store) {
    let say = |line: String| log_as(cfg.log_name.as_deref(), &format!("site manager: {line}"));
    // (With the state in Postgres, a reset's note put in the folder first.)
    crate::host::take_password_note(store, &cfg.data_dir, &say);
    crate::host::follow_password(
        authority,
        &cfg.data_dir,
        store,
        &say,
        cfg.log_name.as_deref(),
    );
    // A restore (`restore`, `restore-snapshot`) that didn't keep the backup's login
    // tokens: every person's withdrawn now, before anything is served (§SM.8), as
    // `host::start` does (a sidecar or tenant never did).
    crate::tokens::switch_off_logins_at_start(authority, &cfg.data_dir, &say);
    // And its API keys, listed as revoked by now.
    crate::tokens::stop_revoked_keys_at_start(authority, &cfg.data_dir, &say);
    // Login tokens chosen at the command line (`revoke-token`; in the folder while
    // it was stopped, or notes in a Postgres store): revoked now, before anything
    // is served (§SM.3.5).
    crate::tokens::revoke_pending_at_start(authority, &cfg.data_dir, store, &say);
}

/// The link's own state at the start: its settings and the releases offered over it.
fn link_state_at_start(
    cfg: &Config,
    store: &Store,
) -> io::Result<(SavedSettings, BTreeMap<String, updates::Offer>)> {
    // The link's own state in the store: its settings, the
    // releases offered over it, the DDNS updater's last address; the files a Site
    // Manager from before kept for them moved in once.
    let saved = load_settings(store, &cfg.data_dir, cfg.log_name.as_deref())?;
    let offers = updates::load_offers(store, &cfg.data_dir, cfg.log_name.as_deref())?;
    crate::link::ddns::move_state_in(store, &cfg.data_dir, cfg.log_name.as_deref())?;
    // A site CA made at this start, sent at once (and the files just moved in gone
    // from the store's copy of the folder).
    if let Err(e) = store.files_sync(&cfg.data_dir) {
        log_as(
            cfg.log_name.as_deref(),
            &format!("site manager: store: files: {e}"),
        );
    }
    Ok((saved, offers))
}

/// The site's broker opened on its store, and the site's event log (the one given, else
/// one opened on the store) published on it.
fn broker_at_start(
    cfg: &Config,
    journal: Option<crate::journal::Journal>,
    store: &Store,
    backend: &Backend,
) -> io::Result<(
    Broker,
    tokio::sync::mpsc::UnboundedReceiver<Hook>,
    crate::journal::Journal,
    idn_store::Probe,
)> {
    // The broker's store beside the Site Manager's (on Postgres its own schema). A
    // sidecar's broker serves no application (its inbox goes to the API), so it stays
    // the file it always was and takes no schema or connections of the database.
    let mqtt_at = cfg.data_dir.join("mqtt.redb");
    let mqtt_at_file = mqtt_at.clone();
    let mqtt_backend = if cfg.endpoint.is_some() {
        Backend::Redb(mqtt_at)
    } else {
        backend.sibling(&mqtt_at, "mqtt")?
    };
    let mqtt_store = Store::open(&mqtt_backend)?;
    // A broker that ran on `mqtt.redb` before: moved in at the first start on Postgres.
    idn_store::snapshot::move_from_redb(&mqtt_store, &mqtt_at_file, idn_mqtt::TABLES)?;
    let probe = mqtt_store.probe();
    let (broker, hooks) = Broker::open_store(mqtt_store)?;
    broker.set_commands(cfg.listen.mqtt_commands);
    // The site's one event log, published on this broker (§SM.6.2).
    let journal = match journal {
        Some(j) => j,
        None => crate::journal::Journal::open(store, &cfg.data_dir, cfg.log_name.clone())?,
    };
    journal.set_broker(broker.clone());
    Ok((broker, hooks, journal, probe))
}

/// Where machines reach the Site Manager: as set through the API, else the start
/// settings (checked already).
fn reach_at_start(cfg: &Config, saved: &SavedSettings) -> Reach {
    Reach {
        quic: cfg.door.is_some(),
        public: saved
            .quic_public
            .clone()
            .unwrap_or_else(|| cfg.off_site.quic_public.clone()),
        stun: saved
            .stun
            .clone()
            .unwrap_or_else(|| cfg.off_site.stun.clone()),
        portmap: saved.portmap.unwrap_or(cfg.off_site.portmap),
        ..Default::default()
    }
}
