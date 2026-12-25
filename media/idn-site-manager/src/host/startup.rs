//! Starting the Site Manager: the store, the authority, the settings and the password.

use super::*;

/// Starts the Site Manager in this process. `say` gets its lines (what it did, the
/// authority's events: join requests, approvals, refusals), as the program prints them.
pub fn start(mut cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle> {
    let say: Arc<dyn Fn(String) + Send + Sync> = Arc::new(say);
    let log_name = cfg.log_name();
    // One name for all of its lines, the link component's among them.
    if let Some(l) = &mut cfg.link {
        l.server.log_name = log_name.clone();
    }
    // Before anything looks for a program (Voice looks once, as it starts).
    if let Some(d) = &cfg.programs_dir {
        idn_common::paths::take_programs_dir(d)?;
    }
    // A share of the record of login tokens out of range: refused here, where the host
    // sees it.
    crate::tokens::per_user_from_env()?;
    std::fs::create_dir_all(&cfg.dir)?;
    // A backup the API staged at the last run put in place before anything in the folder
    // is opened (the store included).
    let mut restored = cfg.restored;
    let staged = cfg.dir.join(idn_open_protocol::backup::STAGED).is_dir();
    if crate::site_lists::apply_staged(&cfg.dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    } else if staged && let Some(u) = idn_open_protocol::backup::staged_unused(&cfg.dir) {
        // (Said to the host too: to a person it is a restore that worked and is gone.)
        say(format!(
            "the staged restore was NOT used ({}): the site is as it was; the copy is kept in {}",
            match u["reason"].as_str() {
                Some("machines_joined") => "machines joined the site since it was staged",
                Some("too_old") => "staged over a week ago",
                _ => "it couldn't be put in place",
            },
            u["kept"].as_str().unwrap_or("its folder")
        ));
    }
    // Restored, and what follows a restore not yet done (the store renewed, the backup's
    // API keys switched off): the folder's mark says so until it is, over restarts and
    // whichever way the backup came (the panel's staged one, `--restore`, `--setup`; kept
    // in memory alone, a renewal that failed once was never tried again, and one restored
    // with `--setup` never renewed at all).
    if cfg.restored && idn_open_protocol::backup::renew_pending(&cfg.dir).is_none() {
        idn_open_protocol::backup::mark_renew(&cfg.dir, "")?;
    }
    let renew = idn_open_protocol::backup::renew_pending(&cfg.dir);
    restored |= renew.is_some();
    // The site's one store first (§SM.2, idn-store.md §ST.6): on Postgres it puts the
    // folder's files back (the site CA's keys and lists, the users, the settings) before
    // the site authority opens them, so a new container on the same database is the same
    // site, not a new CA. What the Site Manager writes there is sent at once
    // (`crate::files::changed`), what libraries write within 30 s.
    let backend = idn_store::Backend::from_env(&cfg.dir.join("site.redb"))?
        .program("idn-site-manager")
        .log_name(log_name.as_deref());
    let store = idn_store::Store::open(&backend)?;
    // The folders the store's copy leaves out. (Which of Voice's recordings it has, Voice
    // says once it runs: until then every one stays, and is written back.)
    let recordings = voice_recordings(&cfg)?;
    store.files_skip(recordings.folders_left_out(&cfg.dir));
    store.files_start(&cfg.dir)?;
    store.files_sync_every(cfg.dir.clone(), Duration::from_secs(30));
    crate::files::register(&cfg.dir, &store, log_name.clone());
    // A site moving from the built-in database to Postgres: its `site.redb` copied in now,
    // before the settings and the site authority below write their first rows there. The
    // move only happens into a store with no rows, so done later (by the link component)
    // it found the new site's options there and never ran: the site started with no
    // machines and an empty revocation list.
    match crate::link::server::sidecar::move_redb_into(&store, &cfg.dir) {
        Ok(Some(rows)) => say(format!(
            "the site's store moved into Postgres ({rows} rows)"
        )),
        Ok(None) => {}
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    }
    // A backup's store put back (§SM.8; on Postgres the database the application put
    // back and marked restored, idn-store.md §ST.10.3): what a restore renews (a new
    // stream id, unused enrolment tokens voided), as after a snapshot's, with the link
    // component or without. The database's mark is cleared once that is done, so the
    // next start's `files_start` doesn't put the folder back from the database again.
    let db_restored = match store.restored() {
        Ok(r) => r,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    let mut renewed = true;
    if (restored && !store.is_postgres()) || db_restored {
        match crate::link::server::sidecar::renew_after_restore_store(&store, log_name.as_deref()) {
            Ok(_) => {
                if db_restored && let Err(e) = store.clear_restored() {
                    say(format!("the database's restore mark not cleared: {e}"));
                }
            }
            Err(e) => {
                renewed = false;
                say(format!(
                    "the restored store not renewed (tried again at the next start): {e}"
                ));
            }
        }
    }
    // The backup's API keys switched off, unless the person restoring kept them: listed
    // as revoked here, stopped when the panel starts (`tokens::mend_revoked_keys`).
    if let Some(note) = &renew {
        // Every person's tokens too, unless kept: marked here, withdrawn below once the
        // site authority is open (`tokens::switch_off_logins`).
        if !crate::tokens::note_has(note, crate::tokens::KEEP_LOGIN_TOKENS)
            && let Err(e) = crate::tokens::mark_logins_off(&cfg.dir)
        {
            renewed = false;
            say(format!(
                "restored: the backup's login tokens not marked to be switched off (tried \
                 again at the next start): {e}"
            ));
        }
        if !crate::tokens::note_has(note, crate::tokens::KEEP_API_KEYS) {
            match crate::tokens::switch_off_api_keys(&cfg.dir) {
                Ok(0) => {}
                Ok(n) => say(format!(
                    "restored: the backup's {n} API keys switched off (make new ones)"
                )),
                Err(e) => {
                    renewed = false;
                    say(format!(
                        "restored: the backup's API keys not switched off (tried again at \
                         the next start): {e}"
                    ));
                }
            }
        }
        if renewed && let Err(e) = idn_open_protocol::backup::renewed(&cfg.dir) {
            say(format!("the restore's mark not cleared: {e}"));
        }
    }
    // The site's one settings store (E6, idn-site-manager.md §SM.5.4), on the store: the
    // site authority keeps its options there from its first moment.
    let settings = match crate::site_settings::SiteSettings::open(&store) {
        Ok(s) => s,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    let a = match open_authority(
        &cfg.dir,
        cfg.passphrase.clone(),
        restored,
        cfg.host.as_ref(),
        &settings,
        &*say,
        log_name.as_deref(),
    ) {
        Ok(a) => a,
        Err(e) => {
            crate::files::unregister(&cfg.dir);
            return Err(e);
        }
    };
    // A site CA made at this start, sent at once.
    crate::files::changed(&cfg.dir);
    // The site password changed while the Site Manager was stopped (the `admin-password`
    // command, a file put in place; with the state in Postgres, its note put in the folder
    // first): the administrator's tokens withdrawn now, before anything is served, as
    // after any change (§SM.3.5).
    take_password_note(&store, &cfg.dir, &*say);
    follow_password(&a, &cfg.dir, &store, &*say, log_name.as_deref());
    // A restore that didn't keep the backup's login tokens: every person's withdrawn now,
    // before anything is served (§SM.8).
    crate::tokens::switch_off_logins_at_start(&a, &cfg.dir, &*say);
    // Login tokens chosen at the command line while stopped (`revoke-token`, the
    // `admin-password` command's advanced choice): revoked now, before anything is
    // served (§SM.3.5).
    crate::tokens::revoke_pending_at_start(&a, &cfg.dir, &store, &*say);
    // The site's one list of users (§SM.3.1), shared by the API, the link and Voice.
    let users = Arc::new(crate::users::Users::new(&cfg.dir, log_name));
    let dir = cfg.dir.clone();
    let r = start_with(cfg, say, a, (store, backend, settings), users);
    if r.is_err() {
        crate::files::unregister(&dir);
    }
    r
}

/// [`start`] once the store, the settings on it and the site authority are open. The
/// order, step by step: the discovery server; the parts the API and the link share; the
/// start's own settings (a new site's window, the password); the link component, then
/// the API (it takes the link's broker); the broker's TCP port when the API didn't start;
/// the hooks between the link and the API; Voice; the link's HTTP port (Voice's routes
/// there); the site on mDNS; and last the events thread.
pub(super) fn start_with(
    cfg: Config,
    say: Arc<dyn Fn(String) + Send + Sync>,
    a: Authority,
    (store, backend, settings): (
        idn_store::Store,
        idn_store::Backend,
        crate::site_settings::SiteSettings,
    ),
    users: Arc<crate::users::Users>,
) -> io::Result<Handle> {
    let server = a.discovery_server(cfg.discovery_port)?;
    let log_name = cfg.log_name();
    let parts = wire_parts(&cfg.dir, &a, &store, &settings, &users, log_name.clone())?;
    say(format!(
        "discovery server listening on port {}",
        server.port()
    ));
    start_settings(&cfg, &a, &store, &*say);
    // The link component's Site Manager side, before the API: the API takes its broker
    // (one per site, §SM.6).
    let (mut link, mut link_error) = start_link_part(
        &cfg,
        &a,
        (&store, &backend),
        &users,
        &parts,
        server.port(),
        &*say,
    );
    let (api, api_error) = start_api(
        &cfg,
        &a,
        server.port(),
        link.as_ref(),
        &users,
        &parts,
        &*say,
    );
    serve_mqtt_without_api(&cfg, link.as_ref(), api.as_ref(), &*say);
    if let (Some(l), Some(p)) = (link.as_ref(), api.as_ref()) {
        hook_link_and_api(l, p);
    }
    let voice = if cfg.voice_options().runs() {
        // (Read and checked once already, before the store's copy began.)
        let recordings = voice_recordings(&cfg)?;
        start_voice(
            &cfg,
            &recordings,
            &a,
            &users,
            &backend,
            (link.as_ref(), api.as_ref()),
            &*say,
        )
    } else {
        None
    };
    // The link component's HTTP port, Voice's routes at `/voice` there.
    if let (Some(l), Some(lc)) = (link.as_mut(), &cfg.link)
        && let Err(e) = serve_link_part(l, lc, api.as_ref(), voice.as_ref(), &*say)
    {
        link_error = Some(e);
    }
    let announcer = if cfg.announce {
        match SiteAnnouncer::start(server.port(), &a.ca_fingerprint()) {
            Ok(x) => Some(x),
            Err(e) => {
                say(format!("announcing the site on mDNS: {e}"));
                None
            }
        }
    } else {
        None
    };
    // Its lines also go to the API's log.
    let say_too: Arc<dyn Fn(String) + Send + Sync> = {
        let (say, api) = (say.clone(), api.clone());
        Arc::new(move |line: String| {
            if let Some(p) = &api {
                p.log(&line);
            }
            say(line);
        })
    };
    let stop = Arc::new(AtomicBool::new(false));
    let last_seen = Arc::new(crate::host_api::LastSeen::default());
    let events = EventsThread {
        a: a.clone(),
        stop: stop.clone(),
        say: say_too,
        api: api.clone(),
        journal: parts.journal.clone(),
        seen: last_seen.clone(),
        link_sm: link.as_ref().map(|l| l.sm.downgrade()),
        link_rt: link.as_ref().map(|l| l.rt.handle().clone()),
        dir: cfg.dir.clone(),
        store: store.clone(),
        topics: parts.topics.clone(),
        log_name: log_name.clone(),
    }
    .spawn()?;
    Ok(Handle {
        authority: a,
        server: Some(server),
        api,
        api_error,
        _announcer: announcer,
        stop,
        events: Some(events),
        dir: cfg.dir,
        journal: parts.journal,
        last_seen,
        keys_noted: Default::default(),
        users,
        settings,
        link,
        link_error,
        voice,
        log_name,
    })
}

/// The parts the API and the link share: the site's one event log, on its one store
/// (§SM.6.2), and its one update manager (§SM.9; its audit the site's until the link takes
/// it over), with the settings store and the machines' topics; their log lines after
/// `log_name` when there is one.
pub(super) fn wire_parts(
    dir: &std::path::Path,
    a: &Authority,
    store: &idn_store::Store,
    settings: &crate::site_settings::SiteSettings,
    users: &Arc<crate::users::Users>,
    log_name: Option<String>,
) -> io::Result<crate::SiteParts> {
    let journal = crate::journal::Journal::open(store, log_name.clone())?;
    journal.take_alerts(a);
    let updates = crate::updates::Updates::new(dir, a.clone(), store.clone(), log_name.clone());
    {
        let u = users.clone();
        updates.set_audit(Arc::new(
            move |by: &str, fp: &str, action: &str, detail: serde_json::Value| {
                let mut detail = detail;
                if !fp.is_empty() {
                    detail["machine"] = fp.into();
                }
                u.audit(by, "", action, &detail, None);
            },
        ));
    }
    Ok(crate::SiteParts {
        journal,
        updates,
        settings: settings.clone(),
        topics: crate::topics::Topics::open(store)?,
        log_name,
    })
}

/// At the start, before [`follow_password`]: a site password reset from the command line
/// into the Postgres store put in the folder (`crate::take_password_note`), what went
/// wrong said with `say`.
pub(crate) fn take_password_note(
    store: &idn_store::Store,
    dir: &std::path::Path,
    say: &(dyn Fn(String) + Send + Sync),
) {
    if let Err(e) = crate::take_password_note(store, dir) {
        say(format!(
            "the site password reset from the command line: {e}"
        ));
    }
}

/// The site password's hash checked at the start against the one the site's store last
/// saw ([`crate::users::follow_site_password`]); what was done said. Not checked (the
/// store can't be read or written): said, and tried again at the next start. Its own log
/// lines after `log_name` when there is one.
pub(crate) fn follow_password(
    a: &Authority,
    dir: &std::path::Path,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
    log_name: Option<&str>,
) {
    match crate::users::follow_site_password(a, dir, store, log_name) {
        Ok(true) => say(
            "the site password was changed while stopped: the administrator's tokens withdrawn"
                .into(),
        ),
        Ok(false) => {}
        Err(e) => say(format!(
            "the site password not checked for a change (tried again at the next start): {e}"
        )),
    }
}

/// What the command line leaves for a running Site Manager without its panel (a sidecar,
/// a tenant, one started without the panel), looked at every 5 seconds ([`Self::look`]):
/// a site password reset followed as at a start ([`crate::users::follow_site_password`]:
/// the administrator's tokens withdrawn unless the reset kept them; with the state in
/// Postgres its note put in the folder first, [`crate::take_password_note`]), and login
/// tokens chosen to be revoked (the folder's file, `tokens::apply_pending_revokes`; the
/// notes in Postgres, `tokens::apply_revoke_notes`). With the panel, its own look does
/// this and ends the sessions too (`State::follow_command_line`). Before,
/// nothing followed until a panel request, or the next start.
#[derive(Default)]
pub(crate) struct CommandLineFollow {
    /// The password file as last followed (`None`: not yet).
    pub(super) password: Option<Option<Vec<u8>>>,
    /// What went wrong at the last look, as said (said again only when it changes).
    pub(super) said: String,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    pub(super) log_name: Option<String>,
}

impl CommandLineFollow {
    /// Nothing followed yet; its lines after `log_name` when there is one.
    pub(crate) fn new(log_name: Option<String>) -> CommandLineFollow {
        CommandLineFollow {
            log_name,
            ..Default::default()
        }
    }

    /// One look: the password file read, the file of tokens to revoke looked for, and in
    /// Postgres the notes read once. What was done said; what went wrong said once.
    pub(crate) fn look(&mut self, a: &Authority, dir: &std::path::Path, store: &idn_store::Store) {
        let name = self.log_name.clone();
        let say = |line: String| {
            crate::link::server::log_as(name.as_deref(), &format!("site manager: {line}"))
        };
        let mut wrong = Vec::new();
        let notes = if store.is_postgres() {
            match store.notes("") {
                Ok(n) => n,
                Err(e) => {
                    wrong.push(format!("the command line's notes not read: {e}"));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if notes.iter().any(|(k, _)| k == crate::PASSWORD_NOTE)
            && let Err(e) = crate::take_password_note(store, dir)
        {
            wrong.push(format!(
                "the site password reset from the command line: {e}"
            ));
        }
        // (While the file can't be read, nothing is followed: not "no password".)
        let followed = crate::read_password_file(dir).and_then(|now| {
            if self.password.as_ref() != Some(&now) {
                if crate::users::follow_site_password(a, dir, store, name.as_deref())? {
                    say("the site password was changed: the administrator's tokens \
                         withdrawn"
                        .into());
                }
                self.password = Some(now);
            }
            Ok(())
        });
        if let Err(e) = followed {
            wrong.push(format!(
                "the site password not checked for a change (tried again): {e}"
            ));
        }
        match crate::tokens::apply_pending_revokes(a, dir) {
            Ok(0) => {}
            Ok(n) => say(format!(
                "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
            )),
            Err(e) => wrong.push(format!(
                "login tokens chosen at the command line not revoked (tried again): {e}"
            )),
        }
        if notes
            .iter()
            .any(|(k, _)| k.starts_with(crate::tokens::REVOKE_NOTE))
        {
            match crate::tokens::apply_revoke_notes(a, store) {
                Ok(0) => {}
                Ok(n) => say(format!(
                    "{n} login token(s) chosen at the command line revoked (every machine \
                     refuses them)"
                )),
                Err(e) => wrong.push(format!(
                    "login tokens chosen at the command line not all revoked (tried again): {e}"
                )),
            }
        }
        let wrong = wrong.join("; ");
        if wrong != self.said {
            if !wrong.is_empty() {
                say(wrong.clone());
            }
            self.said = wrong;
        }
    }
}

/// What the start itself sets: a new site's window for machines, the site password.
pub(super) fn start_settings(
    cfg: &Config,
    a: &Authority,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
) {
    // A new site run by the IDN Node (the installer's, idn-site-manager.md §SM.2.2) opens
    // its window for machines by itself: its own computer's Node, the first to ask,
    // waited for a window no one had opened yet. Each still needs approving.
    if let Some(t) = cfg.open_new_site
        && a.devices().is_empty()
    {
        a.open_pairing(t);
        say(format!(
            "a new site: the window for machines is open for {} minutes",
            t.as_secs() / 60
        ));
    }
    // A password refused (too short) is said, not a reason to stop: a service would only
    // start again and again (a bug run; the program said so and kept serving). Set the
    // one way: a changed password withdraws the administrator's tokens, the same one given
    // again nothing (§SM.3.5). One stored that can't be read is replaced.
    if let Some(p) = &cfg.password {
        let replaced = crate::users::replaces_another(&cfg.dir, p);
        match crate::users::reset_site_password(a, &cfg.dir, store, p, cfg.log_name().as_deref()) {
            Ok(()) => say(crate::users::env_password_set_line(replaced).into()),
            Err(e) => say(format!("site password not taken: {e}")),
        }
    }
}

/// The site's keys opened, with what the start does before: a backup the API staged at the
/// last run (idn-site-manager.md §SM.8) put in place first, and after a restore (that one, or
/// `restored`) this machine's certificate from the restored keys, left beside the folder
/// for its Node to take in. For [`start`] and the program's `--setup`.
pub(crate) fn open_authority(
    dir: &std::path::Path,
    passphrase: Option<String>,
    restored: bool,
    host: Option<&(String, String)>,
    settings: &crate::site_settings::SiteSettings,
    say: &(dyn Fn(String) + Send + Sync),
    log_name: Option<&str>,
) -> io::Result<Authority> {
    // (Already done by `start`, before the store opened: here for `--setup`.)
    let mut restored = restored;
    if crate::site_lists::apply_staged(dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    }
    // A new site takes machines by code or approval (extensions §E.10.10); a site made
    // before keeps what it has. New: no options kept in the settings store yet (not "no
    // CA key": a Node that makes a site makes its keys first).
    let new_site = idn_open_protocol::trust::OptionsStore::load(settings)?.is_none();
    // Its options in the site's one settings store (E6, §SM.5.4), never a file of its own.
    // Its lists there too, each change one transaction.
    let lists = crate::site_lists::SiteLists::open(settings.store(), dir, log_name)?;
    let a = Authority::open_with_stores(
        AuthorityConfig {
            state_dir: dir.to_owned(),
            passphrase,
        },
        Arc::new(settings.clone()),
        lists,
    )?;
    if new_site {
        a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)?;
    }
    say(format!(
        "site authority: CA fingerprint {}",
        a.ca_fingerprint()
    ));
    let machine = match host {
        Some((spki, name)) => match idn_common::hex::unhex(spki.trim()) {
            Some(k) => Some((k, name.clone())),
            None => {
                say("restored: this machine's key isn't hex; no certificate made for it".into());
                None
            }
        },
        None => idn_open_protocol::backup::site_host(),
    };
    // (For a restore later: this machine, in the site already, doesn't stop it.)
    crate::backups::note_this_machine(
        dir,
        machine
            .as_ref()
            .map(|(spki, _)| idn_open_protocol::trust::pki::fingerprint(spki))
            .as_deref(),
    )?;
    // A host that named this machine: in the site from its first start, as the site's
    // own (never again by itself once it was in: one that left or was revoked stays so).
    let first = host.is_some()
        && machine.as_ref().is_some_and(|(spki, _)| {
            !a.ever_enrolled(&idn_open_protocol::trust::pki::fingerprint(spki))
        });
    // The site's CA beside it at every start of a host that named this machine: its Node
    // finds the site by it, and takes this start's address for it.
    if machine.is_some() && (host.is_some() || restored) {
        idn_common::fsutil::write_private(
            &dir.join(idn_open_protocol::backup::HOST_CA),
            &a.ca_der(),
        )?;
    }
    if (restored || first)
        && let Some((spki, name)) = machine
    {
        let (cert, _) = a.enrol_approved(&spki, &name, "app")?;
        idn_common::fsutil::write_private(&dir.join(idn_open_protocol::backup::HOST_CERT), &cert)?;
        say(if restored {
            "restored: this machine's certificate from the restored keys, for its Node".into()
        } else {
            "this machine's certificate, for its Node: in the site as its own".into()
        });
    }
    Ok(a)
}
