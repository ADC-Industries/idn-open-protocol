//! The Node itself: starting it, its accessors, and joining and leaving a site.

use super::*;

impl NodeCore {
    /// What makes the media library's transcripts on request (none: none are made).
    pub fn set_library_transcriber(
        &self,
        t: Option<Arc<dyn idn_library::transcripts::Transcriber>>,
    ) {
        self.media.set_transcriber(t);
    }

    /// The machine's key in state folder `dir` (`device.key`; made there the first time,
    /// the folder too): the Node's at its start, and a host's before it starts it.
    pub(crate) fn device_key_in(dir: &Path) -> io::Result<KeyFile> {
        std::fs::create_dir_all(dir)?;
        let _ = idn_common::fsutil::private_dir(dir);
        KeyFile::load_or_create(&dir.join("device.key"))
    }

    /// Starts the Node with its state in `dir` (created, readable by this account only), as
    /// one user's ([`NodeCore::start_as`]).
    pub fn start(dir: &Path) -> io::Result<Arc<NodeCore>> {
        NodeCore::start_as(dir, false)
    }

    /// [`NodeCore::start`], `service` saying whether it runs as the system's service (not by
    /// hand): an update then stops and starts the service, and the media folder is the
    /// service's own ([`crate::media::media_dir`]).
    pub fn start_as(dir: &Path, service: bool) -> io::Result<Arc<NodeCore>> {
        NodeCore::start_in(dir, service, crate::media::media_dir(dir, service))
    }

    /// [`NodeCore::start_as`] with the media folder `media`: known before the library is
    /// first opened, which indexes the folder and begins its archive and its trash's rule
    /// there.
    pub(super) fn start_in(dir: &Path, service: bool, media: PathBuf) -> io::Result<Arc<NodeCore>> {
        std::fs::create_dir_all(dir)?;
        let _ = idn_common::fsutil::private_dir(dir);
        // Temporary files a write left behind (the Node stopped mid-write): cleared.
        idn_common::fsutil::remove_stale_temps_once(dir);
        // (One that can't be read now is said by the watch, among the problems.)
        let (settings, damaged, settings_unread) =
            match Settings::load_told(&dir.join(SETTINGS_FILE)) {
                Ok((s, damaged)) => (s, damaged, None),
                Err(e) => (Settings::while_unread(), None, Some(e.to_string())),
            };
        // Remembered sites (§N.43): the machine's own settings kept apart from the start.
        if settings_unread.is_none()
            && let Err(e) = sites::make_own_settings(dir, &settings)
        {
            idn_common::log::log_or_stderr(&format!(
                "idn-node: sites: the machine's own settings: {e}"
            ));
        }
        let site_files = match &settings.site {
            Some(slot) => dir.join(sites::SITES_DIR).join(slot),
            None => dir.to_owned(),
        };
        // (The key first: a slot gets a copy of it.)
        let device_key = Self::device_key_in(dir)?;
        let device_open = Identity::from_key(device_key.clone())?;
        let link = LinkConfig::in_dir(dir)?;
        let (events, _) = tokio::sync::broadcast::channel(256);
        // The media folder made now, not only when the service is installed or a file
        // arrives: a Node run by hand had no folder to put a file in for media_send.
        let made = if service {
            crate::media::make_dir(&media)
        } else {
            std::fs::create_dir_all(&media)
        };
        if let Err(e) = made {
            idn_open_protocol::log::log(&format!("the media folder {}: {e}", media.display()));
        }
        // Typed events (§N.41): to the Site Manager as alerts carrying them, once a minute
        // at most per event and subject.
        let alerts: Arc<super::alerts::Queue> = Arc::default();
        let problem_events = idn_web::problems::Events::new();
        {
            let q = alerts.clone();
            problem_events.log.set_sink(move |l| {
                let app = l.detail["app"].as_str().unwrap_or("idn-node").to_owned();
                queue_alert(
                    &q,
                    Alert {
                        at: idn_common::epoch::secs(),
                        app,
                        level: l.level.clone(),
                        text: l.text.clone(),
                        event: l.event.clone(),
                        detail: l.detail.to_string(),
                    },
                );
            });
        }
        let core = Arc::new(NodeCore {
            dir: dir.to_owned(),
            settings: Mutex::new(settings),
            settings_unread: Mutex::new(settings_unread),
            settings_lost: Mutex::default(),
            changing: Mutex::new(()),
            saving_settings: Mutex::new(()),
            making_slot: Mutex::new(()),
            records: sites::RecordCache::default(),
            device_key,
            device_open,
            link,
            member: RwLock::new(Member::default()),
            clients: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(1),
            events,
            log: Mutex::new(VecDeque::new()),
            tokens: Mutex::new(Vec::new()),
            data_panel: idn_web::HandOff::random(),
            stop: AtomicBool::new(false),
            started: Instant::now(),
            sites: Mutex::new(Vec::new()),
            floors: Mutex::default(),
            sync_groups: Mutex::default(),
            levels_told: Mutex::default(),
            key_tickets: Mutex::default(),
            service_changes: Default::default(),
            routes: Mutex::new(RouteTable::load(&site_files.join("routes.xml"))),
            saving_routes: Mutex::new(()),
            telling_routes: Mutex::new(()),
            clock: Mutex::new((None, (0, 0), None)),
            clock_auto: Mutex::new((false, std::time::Instant::now())),
            clock_joined: Mutex::default(),
            clock_said: Mutex::default(),
            offsets: Mutex::default(),
            node_services: Mutex::new(BTreeMap::new()),
            alerts: alerts.clone(),
            problem_events,
            problems_now: Mutex::default(),
            own_faults: Mutex::default(),
            audio_apps: Mutex::default(),
            trial_site: Mutex::default(),
            routers_now: Mutex::default(),
            sites_seen: Mutex::default(),
            sites_seen_list: Mutex::default(),
            auto_switch_override: Default::default(),
            auto_paused: AtomicBool::new(false),
            auto_lost: AtomicBool::new(false),
            site_holds: Mutex::default(),
            on_leave: Mutex::default(),
            own_site_manager: Mutex::default(),
            auto_site_override: Default::default(),
            clock_ports_held: AtomicBool::new(false),
            address_looked: Mutex::default(),
            revoked_said: Mutex::default(),
            unproven_said: Mutex::default(),
            damaged_said: Mutex::default(),
            joined_again: Mutex::default(),
            link_state: Mutex::default(),
            link_status: Mutex::default(),
            site_ask: Mutex::default(),
            sql_states: Mutex::default(),
            link_troubles: Mutex::default(),
            on_settings_read: Mutex::default(),
            token_join: Mutex::default(),
            cancel_join: Mutex::default(),
            pushed_settings: Mutex::default(),
            status_json: Mutex::default(),
            remote_support: Mutex::default(),
            media: crate::media::Media::new(media, NodeStorage::at(dir).locations().clone()),
            offline: Default::default(),
            pin_lock: idn_web::PinLock::default(),
            search_now: AtomicBool::new(false),
            crash_kept: AtomicBool::new(false),
            update_available: Mutex::default(),
            service,
            panel_running: AtomicBool::new(false),
            pairs: crate::pairs::Pairs::load(dir.join("pairs.xml")),
            cloud: CloudCopy::new(dir),
            storage: NodeStorage::at(dir),
            me: std::sync::OnceLock::new(),
        });
        let _ = core.me.set(Arc::downgrade(&core));
        // The library's folders and settings: changed over the site with an
        // administrator's token for this Node (§N.26).
        core.media.set_admin_check({
            let weak = Arc::downgrade(&core);
            idn_web::TokenCheck::builder(idn_library::server::ADMIN_ENGINE)
                .membership(move || weak.upgrade()?.enrollment())
                .build()
        });
        core.media.set_kept_out(vec![dir.to_owned()]);
        // An offline desk asked for by a machine of the site (§N.49).
        core.media.set_desk_requests({
            let weak = Arc::downgrade(&core);
            Arc::new(
                move |from: &idn_open_protocol::channel::Peer, payload: &[u8]| {
                    Some(
                        weak.upgrade()?
                            .offline_desk_asked(&from.fingerprint, payload),
                    )
                },
            )
        });
        // The library's transcripts on request (the `transcripts` feature): whisper at the
        // lowest priority in a worker program, its models in `models` in the state folder.
        #[cfg(feature = "transcripts")]
        core.media.set_transcriber(library_transcriber(dir));
        // A document that was damaged, or is gone while sites are remembered.
        if core.settings_unread().is_none() {
            core.settle_lost_settings(damaged);
        }
        // A server set by hand with no slot: the site there, as setting it makes it.
        core.take_server_without_slot();
        core.listen_for_links();
        core.log(&format!(
            "IDN Node {} ({}) starting; device {} ({}…)",
            env!("CARGO_PKG_VERSION"),
            idn_open_protocol::build_line(),
            core.settings().name,
            &core.device_key.fingerprint()[..16]
        ));
        core.rebuild_member();
        core.apply_library();
        core.restart_clock();
        // A storage location that stops working here, or works again: an event of this
        // machine's.
        core.storage.locations().set_sink({
            let events = core.problem_events.clone();
            move |e| {
                events.emit(e.name, e.level, &e.text, e.fields.clone());
            }
        });
        // A machine its site revokes stops using the site's cloud backup plan.
        core.cloud.set_revoked({
            let weak = Arc::downgrade(&core);
            move || weak.upgrade().is_some_and(|c| c.dropped_by_site())
        });
        let weak = Arc::downgrade(&core);
        std::thread::Builder::new()
            .name("idn-node-watch".into())
            .spawn(move || watch(weak))?;
        let weak = Arc::downgrade(&core);
        std::thread::Builder::new()
            .name("idn-node-site".into())
            .spawn(move || site_loop(weak))?;
        Ok(core)
    }

    /// The media library stopped, first of all as the service ends ([`shutdown`](Self::shutdown)
    /// stops it too): what waits for the Node's threads then doesn't wait for a long request
    /// of the library's they are at.
    pub(crate) fn stop_library(&self) {
        self.media.stop();
    }

    /// Stops the background work (the service is ending).
    pub fn shutdown(&self) {
        let first = !self.stop.swap(true, Ordering::Relaxed);
        // When the site was last active, kept in memory until now. (Once: a second call
        // may come when another Node runs in the folder. Behind a change under way only
        // briefly: it is a time shown, up to an hour older then.)
        let tries = if first { 50 } else { 0 };
        for _ in 0..tries {
            if let Ok(_one_at_a_time) = self.changing.try_lock() {
                self.save_last_active(None);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // (A change being saved ends first, and none is saved after: `put_settings` looks
        // under the same lock. One went on in a folder another Node ran in by then.)
        drop(self.saving_settings.lock_ok());
        self.media.stop();
        self.pairs.stop();
        self.clock.lock_ok().0 = None;
        *self.member.write_ok() = Member::default();
    }

    /// This machine's part of the site's backup to the cloud.
    pub(crate) fn cloud(&self) -> &Arc<CloudCopy> {
        &self.cloud
    }

    /// This machine's storage locations.
    pub(crate) fn storage(&self) -> &Arc<NodeStorage> {
        &self.storage
    }

    /// The state directory (keys, settings, the panel's certificate).
    pub fn state_dir(&self) -> &Path {
        &self.dir
    }

    /// The Site Manager's folder when this Node runs it (§N.12). On Windows beside the
    /// Node's state, not in it: removing the machine's identity (the uninstaller's
    /// question) deletes that folder, and mustn't take the site's keys with it.
    pub fn site_manager_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.dir.with_file_name("IDN Site Manager")
        } else {
            self.dir.join("site-manager")
        }
    }

    /// [`NodeCore::site_manager_dir`], made if need be: private to the account it runs as
    /// (on Windows, beside the Node's state, it would take ProgramData's access, which lets
    /// users read; SYSTEM and administrators only, as the Node's own folder).
    ///
    /// A link or junction there (the folder on another disk) is followed; a folder another
    /// account owns, or one that couldn't be made private, is logged and used as it is
    /// (it was an error before, and the Site Manager didn't start).
    pub(super) fn make_site_manager_dir(&self) -> io::Result<PathBuf> {
        let dir = self.site_manager_dir();
        match idn_common::fsutil::private_dir(&dir) {
            Ok(true) => {}
            Ok(false) => self.log(&format!(
                "site manager: {}: another account's folder: its access left as it is",
                dir.display()
            )),
            Err(e) => {
                self.log(&format!(
                    "site manager: {}: not made private ({e}); used as it is",
                    dir.display()
                ));
                std::fs::create_dir_all(&dir)?;
            }
        }
        // Every time on Windows, owner first: a folder someone else made before (in
        // ProgramData, where standard users may) stayed theirs.
        #[cfg(windows)]
        if let Err(e) = idn_common::fsutil::lock_down_dir(&dir) {
            self.log(&format!("site manager: {e}"));
        }
        Ok(dir)
    }

    /// Why the settings document can't be read, while the Node runs without it.
    pub(super) fn settings_unread(&self) -> Option<String> {
        self.settings_unread.lock_ok().clone()
    }

    /// Refused ([`Code::Busy`]) while the settings document can't be read: a change would be
    /// made to the defaults the Node runs on meanwhile, not to the machine's settings.
    pub(super) fn settings_known(&self) -> io::Result<()> {
        match self.settings_unread() {
            None => Ok(()),
            Some(why) => Err(Code::Busy.io(format!(
                "this machine's settings can't be read now, so nothing is changed: {why}"
            ))),
        }
    }

    /// The settings document looked at again after a start that couldn't read it: once it
    /// reads, it is in force as if it had read at the start (its site too). The ports
    /// already open stay for this run.
    pub(super) fn take_up_settings(&self) {
        if self.settings_unread().is_none() {
            return;
        }
        let Some(one_at_a_time) = self.changing.try_lock_ok() else {
            return;
        };
        let (mut s, damaged) = match Settings::load_told(&self.dir.join(SETTINGS_FILE)) {
            Ok(read) => read,
            Err(e) => {
                *self.settings_unread.lock_ok() = Some(e.to_string());
                return;
            }
        };
        if let Err(e) = sites::make_own_settings(&self.dir, &s) {
            self.log(&format!("sites: the machine's own settings: {e}"));
        }
        self.with_its_routes(|| {
            let mut held = self.settings.lock_ok();
            s.saved_ports = Some((s.panel_port, s.lan_port));
            s.panel_port = held.panel_port;
            // (The network's panel follows its setting; one given for this run stays.)
            if held.lan_port != LAN_PANEL_PORT {
                s.lan_port = held.lan_port;
            }
            s.services_now = held.services_now.clone();
            *held = s;
        });
        *self.settings_unread.lock_ok() = None;
        self.settle_lost_settings(damaged);
        self.take_server_without_slot_held();
        self.rebuild_member();
        self.apply_library();
        self.restart_clock();
        let _ = self.events.send(self.clock_element().to_xml());
        let _ = self.events.send(self.identity().to_xml());
        // The link's modules and its local MQTT endpoint, which found nothing in them at the
        // start. (With `changing` let go: they read through the sites. They stayed off until
        // the next start.)
        drop(one_at_a_time);
        let f = self.on_settings_read.lock_ok().clone();
        if let Some(f) = f {
            f();
        }
    }

    /// The current settings.
    pub fn settings(&self) -> Settings {
        self.settings.lock_ok().clone()
    }

    /// The machine's sample rate (`node::rate`, §N.40): its own setting, else the site
    /// option `audio.rate` for this machine, else 48 kHz; and where it came from.
    pub fn audio_rate(&self) -> (u32, idn_open_protocol::node::rate::Source) {
        let site = self.enrollment().and_then(|e| {
            e.options()
                .for_device(&self.fingerprint())
                .get("audio.rate")
                .map(str::to_owned)
        });
        let r = idn_open_protocol::node::rate::resolve(self.settings().audio_rate, site.as_deref());
        MACHINE_RATE.store(r.0, std::sync::atomic::Ordering::Relaxed);
        r
    }

    /// The device's key fingerprint.
    pub fn fingerprint(&self) -> String {
        self.device_key.fingerprint()
    }

    /// The enrollment, when a server is set.
    pub fn enrollment(&self) -> Option<Arc<Enrollment>> {
        self.member.read_ok().enrollment.clone()
    }

    /// The site passphrase's key (`secure/1`), when one is set: the membership's when
    /// enrolled.
    pub fn site_key(&self) -> Option<Arc<SiteKey>> {
        self.member.read_ok().site.clone()
    }

    /// The machine's `link/1` identity, for the outputs the Node runs itself (its
    /// routers): the one it gives its programs (§E.11.4).
    pub fn link_config(&self) -> LinkConfig {
        self.link.clone()
    }

    /// The media folder as the site's library or not, from the settings (§N.26).
    pub(super) fn apply_library(&self) {
        let s = self.settings();
        self.media.set_library(
            s.data.library,
            &s.name,
            s.interface.as_deref().unwrap_or(""),
        );
    }

    /// The connected programs.
    pub fn clients(&self) -> Vec<Client> {
        self.clients.lock_ok().values().cloned().collect()
    }

    /// The Node's own routers as their thread says now (§N.29): kept for the status, and
    /// each running one registered as an output (kind, full name, port) under the Node's
    /// own entry among the programs, so the status and the report to the Site Manager
    /// list them as they list a program's.
    pub fn set_routers_now(&self, now: Vec<RouterNow>) {
        let regs: BTreeMap<String, Reg> = now
            .iter()
            .filter_map(|r| match &r.state {
                RouterNowState::Running { full_name, port } => Some((
                    r.name.to_lowercase(),
                    Reg {
                        kind: "output".into(),
                        name: full_name.clone(),
                        port: Some(*port),
                        ..Default::default()
                    },
                )),
                RouterNowState::Failed { .. } => None,
            })
            .collect();
        {
            let mut clients = self.clients.lock_ok();
            if regs.is_empty() {
                clients.remove(&OWN_ROUTERS);
            } else {
                clients
                    .entry(OWN_ROUTERS)
                    .or_insert_with(|| Client {
                        app: "IDN Node".into(),
                        pid: std::process::id(),
                        user: std::env::var("USER")
                            .or_else(|_| std::env::var("USERNAME"))
                            .unwrap_or_default(),
                        admin: false,
                        uid: None,
                        owner: None,
                        exe: std::env::current_exe()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default(),
                        since: SystemTime::now(),
                        regs: BTreeMap::new(),
                        out: None,
                        services: None,
                        faults: BTreeMap::new(),
                    })
                    .regs = regs;
            }
        }
        *self.routers_now.lock_ok() = now;
    }

    /// The Node's own routers as their thread last said ([`set_routers_now`]).
    ///
    /// [`set_routers_now`]: Self::set_routers_now
    pub fn routers_now(&self) -> Vec<RouterNow> {
        self.routers_now.lock_ok().clone()
    }

    /// How many of the Node's own routers run now (keeps the machine awake).
    pub fn routers_running(&self) -> usize {
        self.routers_now
            .lock_ok()
            .iter()
            .filter(|r| matches!(r.state, RouterNowState::Running { .. }))
            .count()
    }

    /// How long the Node has run.
    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Whether this machine holds a site certificate: then it neither links nor uses its
    /// links (§N.32).
    pub(super) fn in_site(&self) -> bool {
        self.member
            .read_ok()
            .enrollment
            .as_ref()
            .is_some_and(|e| e.creds().is_some())
    }

    /// Signs a TLS handshake for a program (§N.4.4).
    pub(super) fn sign(&self, key: &str, data: &[u8]) -> Result<Vec<u8>, Refusal> {
        if !is_certificate_verify_input(data) {
            return Err(Code::NotAllowed.why("only TLS 1.3 CertificateVerify inputs are signed"));
        }
        let r = match key {
            "device" => self.device_key.sign(data),
            "link" => self.link.identity.sign(data),
            "site" => match self.member.read_ok().site.clone() {
                Some(k) => k.sign(data),
                None => return Err(Code::NoSite.why("no passphrase set")),
            },
            _ => return Err(Code::NotFound.why(format!("no key {key:?}"))),
        };
        r.map_err(Refusal::from)
    }

    /// The Site Managers found on the LAN (§N.11.4), while no server is set.
    pub fn sites_found(&self) -> Vec<idn_open_protocol::discovery::site::SiteInfo> {
        self.sites.lock_ok().clone()
    }

    /// Locked by the site (N4, idn-site-manager.md §SM.3), as it holds now: only while the machine belongs to
    /// a site, on the LAN or over the link alone, that hasn't revoked or denied it. A machine
    /// the site dropped, or one with no site any more (none active, no server set), is the
    /// machine's own again; else nothing on it could ever unlock it. (A machine that joined
    /// by a token has no server set: its site's lock counted for nothing.)
    pub fn site_locked(&self) -> bool {
        let s = self.settings();
        if !s.site_lock || (s.site.is_none() && s.server.is_none()) {
            return false;
        }
        // Over the link alone, a membership that was revoked has no certificate to start
        // from: after a restart its record says so, or the certificate gone.
        if self.link_only_site(&s)
            && let Some(slot) = &s.site
            && (self.record(slot).revoked
                || !idn_common::fsutil::still_there(&self.slot_dir(slot).join("device.crt")))
        {
            return false;
        }
        let m = self.member.read_ok();
        !matches!(
            m.enrollment.as_ref().map(|e| e.state()),
            Some(TrustState::Revoked | TrustState::Denied | TrustState::NoAuthority)
        )
    }

    /// Whether the active site revoked this machine, or refuses it now: it then stops
    /// using the site's cloud backup plan, whose sign-in it holds (`crate::cloud`).
    pub(crate) fn dropped_by_site(&self) -> bool {
        let m = self.member.read_ok();
        matches!(
            m.enrollment.as_ref().map(|e| e.state()),
            Some(TrustState::Revoked | TrustState::Denied)
        )
    }

    /// A routing matrix watches this machine's levels (idn-routing.md §A.15): the programs
    /// with outputs are told to report them (for 5 s, told again every 2 s while it
    /// watches).
    pub fn watch_levels(&self) {
        {
            let mut t = self.levels_told.lock_ok();
            if t.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                return;
            }
            *t = Some(Instant::now());
        }
        let cids: Vec<u64> = self
            .clients
            .lock_ok()
            .iter()
            .filter(|(_, c)| c.regs.values().any(|r| r.kind == "output"))
            .map(|(cid, _)| *cid)
            .collect();
        let e = Element::new("meters").with_attr("secs", "5");
        for cid in cids {
            self.tell(cid, &e);
        }
    }

    /// Whether a routing matrix asked for levels in the last 5 s (one is open).
    pub(crate) fn matrix_watching(&self) -> bool {
        self.levels_told
            .lock_ok()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    }

    /// The levels of this machine's transmitters, from the last second (§A.15):
    /// `<levels><tx name db/>…</levels>`; asking counts as watching ([`watch_levels`]).
    pub fn levels_element(&self) -> Element {
        self.watch_levels();
        let mut e = Element::new("levels");
        for c in self.clients.lock_ok().values() {
            for r in c.regs.values().filter(|r| r.kind == "output") {
                if let Some((at, db)) = &r.levels
                    && at.elapsed() < Duration::from_secs(1)
                {
                    e = e.with_child(
                        Element::new("tx")
                            .with_attr("name", &r.name)
                            .with_attr("db", db),
                    );
                }
            }
        }
        e
    }

    /// Sends `e` to one program.
    pub(super) fn tell(&self, cid: u64, e: &Element) {
        if let Some(out) = self.clients.lock_ok().get(&cid).and_then(|c| c.out.clone()) {
            out.send(e.to_xml());
        }
    }

    /// How the services the Node service runs itself (the site link, AES67) are doing,
    /// by id: from the supervisor running them.
    pub fn set_node_services(&self, states: BTreeMap<String, BridgeState>) {
        *self.node_services.lock_ok() = states;
    }

    /// How many services are reported now.
    #[cfg(test)]
    pub(crate) fn node_services_reported(&self) -> usize {
        self.node_services.lock_ok().len()
    }

    /// The panel port for this run only (a command-line override).
    pub fn set_panel_port(&self, port: u16) {
        // (Not between a change's save and its being put in force, which would undo it.)
        let _saving = self.saving_settings.lock_ok();
        let mut s = self.settings.lock_ok();
        let now = (s.panel_port, s.lan_port);
        s.saved_ports.get_or_insert(now);
        s.panel_port = port;
    }

    /// The LAN panel port for this run only (a command-line override).
    pub fn set_lan_port(&self, port: u16) {
        // (As [`Self::set_panel_port`].)
        let _saving = self.saving_settings.lock_ok();
        let mut s = self.settings.lock_ok();
        let now = (s.panel_port, s.lan_port);
        s.saved_ports.get_or_insert(now);
        s.lan_port = port;
    }

    /// "Try again now" (§N.4.2).
    pub fn retry(&self) {
        if let Some(e) = self.enrollment() {
            e.retry_now();
        }
    }

    /// Joins the site with a code its Site Manager issued (idn-node.md §N.11.8,
    /// extensions §E.10.10): `"482 913"` or `"482913"`, used once, at once. The site whose
    /// address is set (a new one: the active site stays remembered, §N.43.2).
    pub fn join_code(&self, code: &str) -> Result<(), Refusal> {
        let e = self
            .enrollment()
            .ok_or_else(|| Code::Conflict.why("no site to join: set the site's address first"))?;
        // Already in this very site (it holds its certificate): a typed refusal (§N.41).
        if matches!(
            e.state(),
            idn_open_protocol::trust::TrustState::Enrolled { .. }
        ) {
            let site = self.settings().server.unwrap_or_default();
            let text = format!(
                "this machine is already in the site at {site}: set another site's address to join it"
            );
            self.problem_events.emit(
                "already_in_site",
                "warning",
                &text,
                serde_json::json!({"server": site}),
            );
            return Err(Code::InSite.why(text));
        }
        e.join_with_code(code)?;
        self.cancel_waiting_join();
        self.log("site: a join code typed; asking the site with it");
        Ok(())
    }

    /// Leaves the active site (idn-node.md §N.42, §N.43.3): the site is told first, while
    /// connected (`idn_leave` on the LAN, `idn.link.leave` over the link: it drops the
    /// machine from its list, and it may join again);
    /// its slot (certificates, pushed settings, routes, the audio pool) deleted; the machine
    /// in no site, on its own settings, with no search for one. Other remembered sites stay.
    /// Refused on a machine its site locked, or that runs the site (its Site Manager).
    pub fn leave_site(&self) -> Result<(), Refusal> {
        // A machine its site locked (N4, idn-site-manager.md §SM.3) is let go by its Site Manager, not here.
        if self.site_locked() {
            return Err(Code::SiteLocked
                .why("this machine is locked by its site: its Site Manager removes it"));
        }
        let _one_at_a_time = self.changing.lock_ok();
        self.settings_known()?;
        let before = self.settings();
        if self.runs_own_site_now(&before) {
            return Err(Code::Conflict
                .why("this machine runs the site (its Site Manager): turn that off first"));
        }
        // Saved first, both files, then acted on: told the site and its settings handed
        // back before a save that then failed, the machine was half out of its site, and
        // `own.toml` unsaved kept `auto_site` on, to join again at the next start.
        let mut s = self.compose(&before, None)?;
        s.auto_site = false;
        let own_before = self.own_settings()?;
        let mut own = own_before.clone();
        own.auto_site = false;
        self.save_own(&own)
            .map_err(|e| Refusal::from(e).said(|e| format!("saving: {e}")))?;
        // Once saved, while its membership is still there: the site told it is left.
        let tell_site = || {
            if let Some(e) = self.enrollment() {
                let _ = e.tell_leaving();
            }
            // A site reached by the link (a token join): told over it.
            let tell = self.on_leave.lock_ok().clone();
            if let Some(tell) = tell
                && before.site.is_some()
            {
                tell();
            }
            // The site's pushed settings go with it (its module files, its unattended
            // remote support), however they came.
            self.take_site_settings(serde_json::json!({}));
        };
        // Then the membership, the slot (the site being asked too: the search is off),
        // the routes, the library and the clock follow (`commit`).
        let saved = self.commit(
            &before,
            s,
            Commit {
                drop: before.site.clone(),
                saved: Some(&tell_site),
                ..Default::default()
            },
        );
        if let Err(e) = saved {
            // (Still in the site: its own settings as they were, as far as can be.)
            self.put_back_own(&own_before);
            return Err(Refusal::from(e).said(|e| format!("saving: {e}")));
        }
        // (In no site by choice, whichever was active before the settings were lost.)
        self.site_known();
        // A token join still waiting to be admitted ends too (the usual way to cancel one:
        // the machine in no site yet).
        self.cancel_waiting_join();
        // In no site by choice: not switched back into a remembered one while the Node
        // runs (§N.43.3).
        self.pause_auto_switch();
        // The site's cloud backup plan goes too: its sign-in is the site's, and the copy
        // through it stops.
        self.cloud.forget_plan();
        // And its storage locations, for the same reason.
        self.storage.forget_site();
        self.log("site: left the site (its certificates and settings forgotten)");
        Ok(())
    }

    /// A one-time API session token (§N.6): random, valid for 60 s. Not `full`: its session
    /// can't change who may use the Node, its LAN password, site or passphrase (a program
    /// waiting for approval got a session and approved itself).
    pub fn issue_token(&self, full: bool) -> String {
        let t = idn_open_protocol::random::token_hex(16);
        let mut v = self.tokens.lock_ok();
        v.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(60));
        v.push((t.clone(), Instant::now(), full));
        t
    }

    /// IDN Data's panel key, for its environment.
    pub fn data_panel_key(&self) -> String {
        self.data_panel.key_hex()
    }

    /// A one-time token opening IDN Data's panel.
    pub fn data_panel_token(&self) -> String {
        self.data_panel.issue()
    }

    /// Whether its HTTP API is being served now (set by whoever runs it).
    pub fn set_panel_running(&self, v: bool) {
        self.panel_running.store(v, Ordering::Relaxed);
    }

    /// [`NodeCore::set_panel_running`].
    pub fn panel_running(&self) -> bool {
        self.panel_running.load(Ordering::Relaxed)
    }

    /// Whether this Node runs as the system's service ([`NodeCore::start_as`]): the one word
    /// on it, the link's updates included (handed to the link as it starts).
    pub fn runs_as_service(&self) -> bool {
        self.service
    }

    /// Asks the site for its newest release for this machine (its carrier's product, its
    /// track), now (idn-node.md §N.42): the answer arrives as `update.available` in the
    /// status. No carrier: nothing to ask for.
    pub fn check_updates(&self) -> Result<(), Refusal> {
        let by = self
            .update_managed_by()
            .ok_or_else(|| Code::Conflict.why(crate::update::NO_CARRIER))?;
        let e = self
            .enrollment()
            .ok_or_else(|| Code::NoSite.why("not in a site"))?;
        e.send_to_authority(
            &Element::new("idn_update_check")
                .with_attr("product", &by.product)
                .with_attr("version", &idn_open_protocol::build_line()),
        );
        self.log("updates: asked the site for its newest release");
        Ok(())
    }

    /// The site's answer to [`NodeCore::check_updates`].
    pub(crate) fn take_update_available(&self, version: &str) {
        *self.update_available.lock_ok() = Some((version.to_owned(), idn_common::epoch::secs()));
        let _ = self.events.send(self.identity().to_xml());
    }

    /// `<update …/>` for the status: an update in progress (state, version, progress,
    /// error), the site's newest release as last asked (`available`, `checked_at`), and
    /// the application carrying this Node (`managed_by`, `managed_by_source`).
    pub(crate) fn update_element(&self) -> Element {
        let mut e = self
            .update_progress()
            .map(|u| crate::update::ProgressElement::element(&u))
            .unwrap_or_else(|| Element::new("update"));
        if let Some((v, at)) = self.update_available.lock_ok().clone() {
            e = e
                .with_attr("available", &v)
                .with_attr("checked_at", &at.to_string());
        }
        // Its carrier (idn-site-manager.md §SM.9): the Site Manager offers its releases only.
        crate::update::with_managed(e, self.update_managed_by().as_ref())
    }

    /// The application carrying this Node, whose releases it takes (the hosting program,
    /// else the one registered; idn-site-manager.md §SM.9).
    pub(crate) fn update_managed_by(&self) -> Option<crate::update::ManagedBy> {
        crate::update::managed_by(&self.dir)
    }

    /// This machine's update track: the site's device option `update.track` for it,
    /// `stable` unless set (idn-site-manager.md §SM.9.1).
    pub(crate) fn update_track(&self) -> String {
        self.enrollment()
            .and_then(|e| {
                e.options()
                    .for_device(&self.fingerprint())
                    .get("update.track")
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| idn_open_protocol::release::STABLE.to_owned())
    }

    /// Where an update is: one being fetched (whichever way it was offered), else as
    /// the files say once handed over.
    pub fn update_progress(&self) -> Option<crate::update::Progress> {
        crate::update::progress_now(&self.dir)
    }

    /// An update offered by the Site Manager over the trust connection
    /// (idn-site-manager.md §SM.9): a release of the application carrying this Node,
    /// checked ([`crate::update::check_offer`]) on this machine's track, then fetched from
    /// the Site Manager's panel and handed to the carrier (now or at the next start) as
    /// one offered over the link is ([`crate::update::run_offer`]).
    pub(super) fn take_update(self: &Arc<Self>, e: &Element) -> io::Result<()> {
        use crate::update;
        let refused = |err: io::Error| {
            self.log(&format!(
                "update {} offered by the Site Manager refused: {err}",
                e.attr("version").unwrap_or("")
            ));
            err
        };
        let (manifest, package) =
            update::check_offer(&self.dir, e, Some(&self.update_track())).map_err(refused)?;
        let host = self
            .settings()
            .server
            .ok_or_else(|| Code::NoSite.io("update: not in a site"))?;
        let piece = update::pieces_from_site_manager(&host, e, &manifest).map_err(refused)?;
        let (core, stopping) = (self.clone(), self.clone());
        update::run_offer(
            &self.dir,
            self.service,
            update::Offer {
                manifest,
                package,
                proof: update::proof_of(e),
                now: e.attr("when") != Some("restart"),
            },
            update::OfferWay {
                piece: Box::new(piece),
                fetch: update::site_manager_fetch(),
                // (The Node's status has it: `update_progress`.)
                tell: Box::new(|_: &update::Progress| {}),
                log: Box::new(move |l: &str| core.log(l)),
                stopped: Arc::new(move || stopping.stop.load(Ordering::Relaxed)),
            },
        )
    }

    /// Looks for a Site Manager on the network now (with no site set and finding on; a
    /// single one found is joined, as always: §N.11.4).
    pub fn search_sites_now(&self) {
        self.search_now.store(true, Ordering::Relaxed);
    }
}

/// The transcriber the library's transcripts are made with: whisper's, its models read
/// from `models` in the state folder `dir` (installed there beforehand as
/// `ggml-NAME.bin`; nothing is downloaded). One that can't start is said in the log, and
/// the library makes no transcripts.
#[cfg(feature = "transcripts")]
fn library_transcriber(dir: &Path) -> Option<Arc<dyn idn_library::transcripts::Transcriber>> {
    let cfg = idn_captions::TranscribeConfig::new(idn_common::speech::models_dir(dir));
    match idn_captions::Transcriber::start(cfg) {
        Ok(t) => Some(Arc::new(t)),
        Err(e) => {
            idn_open_protocol::log::log(&format!(
                "library: transcripts are off (the transcriber didn't start): {e}"
            ));
            None
        }
    }
}
