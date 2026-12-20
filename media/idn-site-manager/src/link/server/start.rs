//! Starting the Site Manager, and the tasks kept for its life.

use super::*;

impl SiteManager {
    /// Opens the volume (creating the site CA on first start) and starts listening on
    /// QUIC; the WebSocket side is [`SiteManager::router`], served by the caller's HTTP
    /// server.
    pub async fn start(cfg: Config) -> io::Result<SiteManager> {
        std::fs::create_dir_all(&cfg.data_dir)?;
        updates::sweep_release_parts(&cfg.data_dir);
        // The store first: on Postgres it puts the state folder's files back (the site CA's
        // folder, the settings) before anything there is opened (idn-store.md §ST.6). The
        // Site Manager this is part of opened it already, before its site authority.
        let (store, backend, opened_here) = match &cfg.store {
            Some((s, b)) => (s.clone(), b.clone(), false),
            None => {
                let mut backend = match &cfg.store_at {
                    Some(b) => b.clone(),
                    None => Backend::from_env(&cfg.data_dir.join("site.redb"))?,
                }
                .program("idn-site-manager");
                if let Some(schema) = &cfg.store_schema {
                    backend = backend.with_schema(schema)?;
                }
                let store = Store::open(&backend)?;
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
        // The application put a backup of the database back and marked it restored: what
        // a restore of a snapshot renews is renewed here too (a new stream id, unused
        // tokens voided; idn-store.md §ST.10.3). The mark is cleared only once
        // that is done: a renewal that fails is done again at the next start.
        if store.restored()? {
            sidecar::renew_after_restore_store(&store)?;
            store.clear_restored()?;
        }
        // What the site CA and other libraries write in the folder on their own reaches
        // the store within this long; the Site Manager's own writes are sent at once
        // (`files_changed`). (The Site Manager that opened it set this up already.)
        // And the store registered for the folder, as the Site Manager this is part of
        // registers the one it opened: the writes of users, machines, tokens and keys
        // reach it at once (`crate::files::changed`), not at the next sync. Let go if the
        // start fails (the guard dropped) or when it stops (`shutdown`).
        let store_kept = opened_here.then(|| {
            store.files_sync_every(cfg.data_dir.clone(), Duration::from_secs(30));
            crate::files::keep_store(&cfg.data_dir, &store)
        });
        // The site's one settings store (E6, §SM.5.4), and the authority's options in it:
        // one opened here from its first moment; one given (the Site Manager's, already
        // there) kept there from now on.
        let settings = crate::site_settings::SiteSettings::open(&store)?;
        let authority = match &cfg.authority {
            Some(a) => {
                a.keep_options_in(Arc::new(settings.clone()))?;
                a.clone()
            }
            None => {
                let dir = cfg.data_dir.join("authority");
                std::fs::create_dir_all(&dir)?;
                // Its lists in the store too.
                let lists = crate::site_lists::SiteLists::open(&store, &dir)?;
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
        // The site password changed while it was stopped (the `admin-password` command, a
        // file put in place): the administrator's tokens withdrawn now, as after any change
        // (§SM.3.5). (The Site Manager this is part of did so already.)
        if cfg.authority.is_none() {
            let say = |line: String| idn_open_protocol::log::log(&format!("site manager: {line}"));
            // (With the state in Postgres, a reset's note put in the folder first.)
            crate::host::take_password_note(&store, &cfg.data_dir, &say);
            crate::host::follow_password(&authority, &cfg.data_dir, &store, &say);
            // A restore (`restore`, `restore-snapshot`) that didn't keep the backup's login
            // tokens: every person's withdrawn now, before anything is served (§SM.8), as
            // `host::start` does (a sidecar or tenant never did).
            crate::tokens::switch_off_logins_at_start(&authority, &cfg.data_dir, &say);
            // Login tokens chosen at the command line (`revoke-token`; in the folder while
            // it was stopped, or notes in a Postgres store): revoked now, before anything
            // is served (§SM.3.5).
            crate::tokens::revoke_pending_at_start(&authority, &cfg.data_dir, &store, &say);
        }
        // The link's own state in the store: its settings, the
        // releases offered over it, the DDNS updater's last address; the files a Site
        // Manager from before kept for them moved in once.
        let saved = load_settings(&store, &cfg.data_dir)?;
        let offers = updates::load_offers(&store, &cfg.data_dir)?;
        crate::link::ddns::move_state_in(&store, &cfg.data_dir)?;
        // A site CA made at this start, sent at once (and the files just moved in gone
        // from the store's copy of the folder).
        if let Err(e) = store.files_sync(&cfg.data_dir) {
            idn_open_protocol::log::log(&format!("site manager: store: files: {e}"));
        }
        let tls = Arc::new(idn_link::tls::server_config(
            &authority.server_creds(),
            &authority.ca_der(),
        )?);
        let (events, _) = broadcast::channel(1024);
        // The broker's store beside the Site Manager's (on Postgres its own schema). A
        // sidecar's broker serves no application (its inbox goes to the API), so it stays
        // the file it always was and takes no schema or connections of the database.
        let mqtt_at = cfg.data_dir.join("mqtt.redb");
        let mqtt_at_file = mqtt_at.clone();
        let mqtt_backend = if cfg.sidecar.is_some() {
            Backend::Redb(mqtt_at)
        } else {
            backend.sibling(&mqtt_at, "mqtt")?
        };
        let mqtt_store = Store::open(&mqtt_backend)?;
        // A broker that ran on `mqtt.redb` before: moved in at the first start on Postgres.
        idn_store::snapshot::move_from_redb(&mqtt_store, &mqtt_at_file, idn_mqtt::TABLES)?;
        let (broker, hooks) = Broker::open_store(mqtt_store)?;
        broker.set_commands(cfg.mqtt_commands);
        // The site's one event log, published on this broker (§SM.6.2).
        let journal = match &cfg.journal {
            Some(j) => j.clone(),
            None => crate::journal::Journal::open(&store)?,
        };
        journal.set_broker(broker.clone());
        let updates = match &cfg.updates {
            Some(u) => u.clone(),
            None => crate::updates::Updates::new(&cfg.data_dir, authority.clone(), store.clone()),
        };
        let reach = Reach {
            quic: cfg.quic.is_some(),
            public: match &saved.quic_public {
                Some(p) => Some(p.clone()).filter(|p| !p.is_empty()),
                None => cfg.quic_public.clone(),
            },
            stun: saved.stun.clone().unwrap_or_else(|| cfg.stun.clone()),
            portmap: saved.portmap.unwrap_or(cfg.portmap),
            ..Default::default()
        };
        let users = cfg
            .users
            .clone()
            .unwrap_or_else(|| Arc::new(crate::users::Users::new(&cfg.data_dir)));
        let audit_writer = users_audit::AuditWriter::new(users.audit_file());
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
            ddns: Arc::new(Mutex::new(None)),
            tunnel: Arc::new(Mutex::new(None)),
            tunnel_url: Mutex::new(None),
            rt: tokio::runtime::Handle::current(),
            new_records: Mutex::new(()),
            keys_noted: Default::default(),
            enrolling: Mutex::new(std::collections::HashSet::new()),
            online: Mutex::new(HashMap::new()),
            settings_owed: Mutex::new(HashMap::new()),
            settings_one: Mutex::new(HashMap::new()),
            sides: Mutex::new(None),
            events,
            broker,
            journal,
            updates,
            commands_let_go: tokio::sync::Notify::new(),
            answers: Mutex::new(HashMap::new()),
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
            tasks: Mutex::new(Vec::new()),
            door: Mutex::new(None),
            quic: Mutex::new(None),
            reach: Mutex::new(reach),
            offers: tokio::sync::watch::channel(0).0,
            stun_now: tokio::sync::Notify::new(),
            punched: Mutex::new(HashMap::new()),
            direct_asks: Mutex::new(HashMap::new()),
            portmap_now: tokio::sync::Notify::new(),
            site_media_now: tokio::sync::Notify::new(),
            ddns_task: Mutex::new(None),
            tunnel_task: Mutex::new(None),
            gateway: Mutex::default(),
            mapping: Mutex::new(None),
            portmap_busy: tokio::sync::Mutex::new(()),
            files: files::State::new(&cfg),
            streams: Default::default(),
            life: Life::new(),
            per_address: per_address::PerAddress::new(cfg.links_per_address, cfg.link_ipv6_block),
            sidecar: sidecar::State::new(),
            store_kept: Mutex::new(store_kept),
        }));
        // From here on a failed step ends what the start began (its tasks hold it, and
        // with it the store, the broker, DDNS and the tunnel); let go once started.
        let mut started = StartGuard(Some(sm.clone()));
        // The site's one audit is the store's from now on (§SM.3.3).
        sm.audit_into_store();
        // The link's way for updates, and the update manager's audit the link's (its
        // machine field).
        sm.0.updates
            .set_link(Arc::new(updates::LinkWay(sm.downgrade())));
        let w = sm.downgrade();
        sm.0.updates.set_audit(Arc::new(
            move |by: &str, fp: &str, action: &str, detail: serde_json::Value| {
                if let Some(sm) = w.upgrade() {
                    sm.audit(by, fp, action, detail);
                }
            },
        ));
        // Remote support to machines on the LAN with no link (§SM.10.7).
        sm.take_node_traffic();
        // Settings for a Node on the link alone (its name, the site's values) go there.
        sm.0.authority.set_node_link(Some(sm.node_link()));
        if let Some(addr) = cfg.mqtt {
            sm.serve_mqtt_tcp(addr).await?;
        }
        // Every machine is offline until it connects.
        for m in sm.machines().unwrap_or_default() {
            sm.publish_status(&m.fingerprint);
        }
        sm.sidecar_start()?;
        // (Its tasks for its life are kept, to be ended by `shutdown`: each holds it, and
        // with it the store and the QUIC port, as long as it runs.)
        if cfg.sidecar.is_none() {
            sm.keep_task(tokio::spawn(sm.clone().deliver()));
        }
        sm.keep_task(tokio::spawn(sm.clone().hooks(hooks)));
        // Commands held when it stopped: on their way again (the machine's claim keeps
        // one from running twice).
        sm.resume_commands();
        // Settings a machine didn't take, sent again while it is reached either way.
        sm.keep_task(tokio::spawn(sm.clone().retry_settings()));
        sm.keep_task(tokio::spawn(sm.clone().announce()));
        // Its names kept on its public address, and its tunnel with the address through it
        // given to machines (§SM.17): as set through the API, else the start settings.
        let (ddns, tunnel) = sm.remote_at_start();
        sm.run_ddns(ddns);
        sm.run_tunnel(tunnel);
        if let Some(addr) = cfg.quic {
            let door = Arc::new(idn_nat::door::Door::bind(addr, transport::door_limits())?);
            let (creds, ca) = (sm.0.authority.server_creds(), sm.0.authority.ca_der());
            let q = Arc::new(transport::QuicServer::on_door(door.clone(), creds, ca));
            idn_open_protocol::log::log(&format!(
                "site manager: the door (QUIC) on UDP {}",
                q.local_addr()?
            ));
            *sm.0.door.lock_ok() = Some(door);
            *sm.0.quic.lock_ok() = Some(q.clone());
            // Its public address learned by STUN, for hole punching (idn-link.md §L.4.4).
            sm.keep_task(tokio::spawn(sm.clone().learn_public()));
            // And by asking the router to forward it, when that is on (idn-link.md §L.4.4).
            sm.keep_task(tokio::spawn(sm.clone().keep_port_mapped()));
            let me = sm.clone();
            sm.keep_task(tokio::spawn(async move {
                while let Some(link) = q.accept().await {
                    let me = me.clone();
                    tokio::spawn(async move { me.link(link).await });
                }
            }));
        }
        // Remote sites' and off-site machines' media and trust over their links.
        sm.start_site_media()?;
        // Old item ids and tokens long run out forgotten every hour (off the runtime's
        // workers: each is a commit).
        let me = sm.clone();
        sm.keep_task(tokio::spawn(async move {
            loop {
                let m2 = me.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = m2.prune_seen();
                    let _ = m2.prune_tokens();
                    // (And dead letters past their age, should none be made meanwhile.)
                    if m2.dead_prune_due() {
                        m2.dead_prune_logged();
                    }
                })
                .await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }));
        // A link-only Site Manager (a sidecar, a tenant) has no panel to follow what the
        // command line leaves while it runs (`admin-password`; `revoke-token` with the state
        // in Postgres): looked at every 5 s, as at its start, off the runtime's workers (a
        // file read and a look for another; in Postgres one query of the notes). (The
        // Site Manager this is part of looks itself.)
        if cfg.authority.is_none() {
            let me = sm.clone();
            sm.keep_task(tokio::spawn(async move {
                let mut follow = crate::host::CommandLineFollow::default();
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let m2 = me.clone();
                    follow = tokio::task::spawn_blocking(move || {
                        follow.look(&m2.0.authority, &m2.0.cfg.data_dir, &m2.0.store);
                        follow
                    })
                    .await
                    .unwrap_or_default();
                }
            }));
        }
        started.0 = None;
        Ok(sm)
    }

    /// A task that runs for the Site Manager's life, ended by [`shutdown`](Self::shutdown).
    pub(crate) fn keep_task<T>(&self, h: tokio::task::JoinHandle<T>) {
        self.0.tasks.lock_ok().push(h.abort_handle());
    }

    /// The tasks kept for its life ended and its QUIC endpoint closed (the last of a
    /// stop): what they held (the Site Manager, its store, the UDP port) let go.
    pub(crate) fn end_tasks(&self) {
        for t in std::mem::take(&mut *self.0.tasks.lock_ok()) {
            t.abort();
        }
        self.0.quic.lock_ok().take();
        if let Some(d) = self.0.door.lock_ok().take() {
            d.close();
        }
    }

    /// TCP for MQTT clients on `addr`, served by the site's broker for the Site Manager's
    /// life.
    pub(crate) async fn serve_mqtt_tcp(&self, addr: SocketAddr) -> io::Result<()> {
        let l = tokio::net::TcpListener::bind(addr).await?;
        idn_open_protocol::log::log(&format!("site manager: MQTT on TCP {}", l.local_addr()?));
        // A container's: every client with a login (its loopback may be the host's).
        self.keep_task(tokio::spawn(crate::mqtt_site::accept(
            l,
            self.0.broker.clone(),
            false,
        )));
        Ok(())
    }
}
