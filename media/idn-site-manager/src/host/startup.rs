//! Starting the Site Manager: the store, the authority, the settings and the password.

use super::*;

/// Starts the Site Manager in this process. `say` gets its lines (what it did, the
/// authority's events: join requests, approvals, refusals), as the program prints them. A
/// folder without a site gets a new one ([`Handle::new_site`]); see [`start_existing`].
pub fn start(cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle> {
    start_in(cfg, say, false)
}

/// [`start`] for a site that is there: refused (`no_site`) when neither the folder nor the
/// database holds one, and nothing made. For a host that knows its site was set up before: a
/// folder whose disk isn't mounted looks like a new one, and would get a site of its own,
/// with new keys no machine knows.
pub fn start_existing(
    cfg: Config,
    say: impl Fn(String) + Send + Sync + 'static,
) -> io::Result<Handle> {
    start_in(cfg, say, true)
}

/// What a host is told of a staged restore that was set aside at this start: `unused` is
/// [`idn_open_protocol::backup::staged_unused`]'s.
fn staged_not_used(unused: &serde_json::Value) -> String {
    let kept = unused["kept"].as_str().unwrap_or("its folder");
    let why = match unused["reason"].as_str() {
        Some("machines_joined") => "machines joined the site since it was staged",
        Some("too_old") => "staged over a week ago",
        // (Its tries wrote its files over the folder's, one after the other.)
        _ => {
            let backup = match unused["backup"].as_str() {
                Some(b) if !b.is_empty() => b,
                _ => "a backup",
            };
            return format!(
                "the staged restore ({backup}) could NOT be put in place whole, and was given \
                 up: the site's folder may be part restored, some files from that backup and \
                 the others as they were, and the site starts on it as it is; make room or \
                 clear what is in the way, then restore the backup again (part_restored); the \
                 copy is kept in {kept}"
            );
        }
    };
    format!(
        "the staged restore was NOT used ({why}): the site is as it was; the copy is kept in {kept}"
    )
}

fn start_in(
    mut cfg: Config,
    say: impl Fn(String) + Send + Sync + 'static,
    existing: bool,
) -> io::Result<Handle> {
    let say = guarded(say);
    let log_name = cfg.log_name();
    // (Its link component was started without it, unsaid: machines waited for no
    // revocations, and the application's stream answered that there is none.)
    if cfg
        .link
        .as_ref()
        .is_some_and(|l| l.server.endpoint.is_some())
    {
        return Err(crate::Code::Unsupported.io_as(
            io::ErrorKind::InvalidInput,
            "link.server.endpoint: an application's own endpoint runs by itself \
             (link::server::SiteManager::start), not in a hosted Site Manager",
        ));
    }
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
    // Where the site's store is: named by the program for its link component, else the
    // environment's. (The program's was passed over here, and the site's state went into
    // the folder's own database unsaid.)
    let store_at = cfg
        .link
        .as_ref()
        .map(|l| l.server.store.clone())
        .unwrap_or_default();
    let store_file = cfg.dir.join(crate::site_lists::STORE_FILE);
    let backend = store_at.backend(&store_file, log_name.as_deref())?;
    crate::restores::refuse_other_file(&backend, &cfg.dir)?;
    let on_file = backend.redb_file().is_some();
    let ca_key = cfg.dir.join("ca.key");
    let staged = cfg.dir.join(idn_open_protocol::backup::STAGED).is_dir();
    if existing && on_file && !staged && !ca_key.exists() {
        return Err(crate::restores::no_site(&cfg.dir));
    }
    std::fs::create_dir_all(&cfg.dir)?;
    crate::restores::refuse_under_way(&cfg.dir)?;
    // A backup the API staged at the last run put in place before anything in the folder
    // is opened (the store included).
    let mut restored = cfg.restored;
    if crate::site_lists::apply_staged(&cfg.dir)? {
        say("restored the backup the panel staged".into());
        restored = true;
    } else if staged && let Some(u) = idn_open_protocol::backup::staged_unused(&cfg.dir) {
        // (Said to the host too: to a person it is a restore that worked and is gone.)
        say(staged_not_used(&u));
    }
    // Restored, and what follows a restore not yet done (the store renewed, the backup's
    // API keys switched off): the folder's mark says so until it is, over restarts and
    // whichever way the backup came (the panel's staged one, `--restore`, `--setup`; kept
    // in memory alone, a renewal that failed once was never tried again, and one restored
    // with `--setup` never renewed at all).
    let mut renew = crate::restores::pending_renewal(&cfg.dir)?;
    if cfg.restored && renew.is_none() {
        idn_open_protocol::backup::mark_renew(&cfg.dir, "")?;
        renew = Some(String::new());
    }
    restored |= renew.is_some();
    // The site's one store first (§SM.2, idn-store.md §ST.6): on Postgres it puts the
    // folder's files back (the site CA's keys and lists, the users, the settings) before
    // the site authority opens them, so a new container on the same database is the same
    // site, not a new CA. What the Site Manager writes there is sent at once
    // (`crate::files::changed`), what libraries write within 30 s.
    if on_file {
        crate::restores::refuse_lost_store(&store_file, &cfg.dir, &cfg.dir)?;
    }
    let store = idn_store::Store::open(&backend)?;
    crate::backups::sweep_half_made(&cfg.dir);
    crate::netaudio_pool::forget(&cfg.dir);
    // The folders the store's copy leaves out. (Which of Voice's recordings it has, Voice
    // says once it runs: until then every one stays, and is written back.)
    let recordings = voice_recordings(&cfg)?;
    let mut left_out = recordings.folders_left_out(&cfg.dir);
    if cfg.voice_elsewhere {
        // (Its own program's, which writes them while this one is away: an older copy was put
        // over them at each start.)
        left_out.push("voice".into());
    }
    store.files_skip(left_out);
    store.files_start(&cfg.dir)?;
    // (With the state in Postgres, its keys are in the folder by now.)
    let new_site = !ca_key.exists();
    if existing && new_site {
        return Err(crate::restores::no_site(&cfg.dir));
    }
    store.files_sync_every(cfg.dir.clone(), Duration::from_secs(30));
    // (Let go when this start fails, by a panic too: the folder would count as running for
    // the process's life, its store held open.)
    let store_kept = crate::files::keep_store(&cfg.dir, &store, log_name.clone());
    // A site moving from the built-in database to Postgres: its `site.redb` copied in now,
    // before the settings and the site authority below write their first rows there. The
    // move only happens into a store with no rows, so done later (by the link component)
    // it found the new site's options there and never ran: the site started with no
    // machines and an empty revocation list.
    if let Some(rows) = crate::link::server::sidecar::move_redb_into(&store, &cfg.dir)? {
        say(format!(
            "the site's store moved into Postgres ({rows} rows)"
        ));
    }
    // A backup's store put back (§SM.8; on Postgres the database the application put
    // back and marked restored, idn-store.md §ST.10.3): what a restore renews (a new
    // stream id, unused enrolment tokens voided), as after a snapshot's, with the link
    // component or without.
    let db_restored = store.restored()?;
    let mut renewed = true;
    if (restored && !store.is_postgres()) || db_restored {
        // (The events that waited for the store are another moment's too, or another
        // site's: gone before the event log reads them.)
        if let Err(e) = crate::restores::forget_late_events(&cfg.dir).and_then(|()| {
            crate::link::server::sidecar::renew_after_restore_store(&store, log_name.as_deref())
                .map(drop)
        }) {
            renewed = false;
            say(format!(
                "the restored store not renewed (tried again at the next start): {e}"
            ));
        }
    }
    // The backup's API keys and login tokens switched off, unless the person restoring kept
    // them (a restored database's always). The database's mark is cleared once all that is
    // done, so the next start's `files_start` doesn't put the folder back from the database
    // again.
    if db_restored {
        crate::restores::finish_database(&store, &cfg.dir, renewed, &*say);
    } else if let Some(note) = &renew {
        crate::restores::finish(&cfg.dir, note, renewed, &*say);
    }
    // The site's one settings store (E6, idn-site-manager.md §SM.5.4), on the store: the
    // site authority keeps its options there from its first moment.
    let settings = crate::site_settings::SiteSettings::open(&store)?;
    let a = open_authority(
        &cfg.dir,
        cfg.passphrase.clone(),
        restored,
        cfg.host.as_ref(),
        &settings,
        &*say,
        log_name.as_deref(),
    )?;
    if new_site {
        say(format!(
            "a new site was made in {} (it held none)",
            cfg.dir.display()
        ));
    }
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
    // And its API keys, listed as revoked by now: stopped, with the panel or without.
    crate::tokens::stop_revoked_keys_at_start(&a, &cfg.dir, &*say);
    // Login tokens chosen at the command line while stopped (`revoke-token`, the
    // `admin-password` command's advanced choice): revoked now, before anything is
    // served (§SM.3.5).
    crate::tokens::revoke_pending_at_start(&a, &cfg.dir, &store, &*say);
    // The site's one list of users (§SM.3.1), shared by the API, the link and Voice.
    let users = Arc::new(crate::users::Users::new(&cfg.dir, log_name));
    let mut h = start_with(cfg, say, a, (store, backend, settings), users)?;
    h.new_site = new_site;
    h.store_kept = Some(store_kept);
    Ok(h)
}

/// The host's `say`, a panic in it kept to itself. (One ended the thread that said the
/// line: the site's events, its machines' comings and goings, stopped until a restart.)
pub(super) fn guarded(
    say: impl Fn(String) + Send + Sync + 'static,
) -> Arc<dyn Fn(String) + Send + Sync> {
    Arc::new(move |line: String| {
        // (The panic hook has reported it.)
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| say(line)));
    })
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
    a.set_public_addresses(cfg.discovery_public.clone());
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
            &parts.journal,
            &say,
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
        beat: Default::default(),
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
        new_site: false,
        store_kept: None,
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
    let journal = crate::journal::Journal::open(store, dir, log_name.clone())?;
    journal.take_alerts(a);
    let updates = crate::updates::Updates::new(dir, a.clone(), store.clone(), log_name.clone());
    updates.set_audit(crate::updates::audit_of(users));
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
/// this and ends the sessions too (`State::follow_command_line`): the same look
/// ([`look_at_marks`]), the password followed its way. Before, nothing followed until a
/// panel request, or the next start.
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

    /// One look ([`look_at_marks`]), a changed password file followed as at a start.
    pub(crate) fn look(&mut self, a: &Authority, dir: &std::path::Path, store: &idn_store::Store) {
        let CommandLineFollow {
            password,
            said,
            log_name,
        } = self;
        let name = log_name.as_deref();
        look_at_marks(said, name, a, dir, store, |say| {
            // (While the file can't be read, nothing is followed: not "no password".)
            let followed = crate::read_password_file(dir).and_then(|now| {
                if password.as_ref() != Some(&now) {
                    if crate::users::follow_site_password(a, dir, store, name)? {
                        say("the site password was changed: the administrator's tokens \
                             withdrawn"
                            .into());
                    }
                    *password = Some(now);
                }
                Ok(())
            });
            followed.err().map(not_followed).into_iter().collect()
        });
    }
}

/// Why a change of the site password wasn't followed at a look.
pub(crate) fn not_followed(e: io::Error) -> String {
    format!("the site password not checked for a change (tried again): {e}")
}

/// One look at what the command line left for a running Site Manager (`admin-password`,
/// `revoke-token`), every 5 seconds, with the panel (`State::follow_command_line`) and
/// without it ([`CommandLineFollow`]): with the state in Postgres, a site password reset's
/// note put in the folder ([`crate::take_password_note`]); the password file followed with
/// `password` (given what says a line; it returns what went wrong), a reset written
/// straight into the folder too; then the login tokens chosen to be revoked, from the
/// folder's file ([`crate::tokens::apply_pending_revokes`]) and in Postgres from their
/// notes ([`crate::tokens::apply_revoke_notes`]). A file read and a look for another; in
/// Postgres one query of the notes. What was done is said, what went wrong once until it
/// changes (`said`), after `log_name` when there is one.
pub(crate) fn look_at_marks(
    said: &mut String,
    log_name: Option<&str>,
    a: &Authority,
    dir: &std::path::Path,
    store: &idn_store::Store,
    password: impl FnOnce(&dyn Fn(String)) -> Vec<String>,
) {
    let say =
        |line: String| crate::link::server::log_as(log_name, &format!("site manager: {line}"));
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
    wrong.extend(password(&say));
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
            Err(e) => wrong.push(format!(
                "login tokens chosen at the command line not all revoked (tried again): {e}"
            )),
            r => crate::tokens::say_revoke_notes(r, &say),
        }
    }
    let wrong = wrong.join("; ");
    if wrong != *said {
        if !wrong.is_empty() {
            say(wrong.clone());
        }
        *said = wrong;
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
    if a.passphrase_joins() == idn_authority::PassphraseJoins::On
        && a.join_mode() != idn_open_protocol::trust::JoinMode::CodeAndApproval
    {
        say(
            "a site passphrase is set: any machine that knows it joins by itself, nobody asked \
             (it encrypts nothing in the site's folder)"
                .into(),
        );
    }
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
            .map(|(spki, _)| idn_open_protocol::trust::pki::key_fingerprint(spki))
            .as_deref(),
    )?;
    // A host that named this machine: in the site from its first start, as the site's
    // own (never again by itself once it was in: one that left or was revoked stays so).
    let first = host.is_some()
        && machine.as_ref().is_some_and(|(spki, _)| {
            !a.ever_enrolled(&idn_open_protocol::trust::pki::key_fingerprint(spki))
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

#[cfg(test)]
mod tests {
    use super::staged_not_used;
    use serde_json::json;

    /// Only a restore that changed nothing is said to have left the site as it was.
    #[test]
    fn a_part_restored_folder_is_said_to_be_one() {
        let said = |reason: &str| {
            staged_not_used(&json!({"reason": reason, "kept": "restore-pending.x-1",
                "backup": "the backup of 2026-12-20 01:00"}))
        };
        for reason in ["machines_joined", "too_old"] {
            let text = said(reason);
            assert!(text.contains("the site is as it was"), "{text}");
            assert!(text.contains("restore-pending.x-1"), "{text}");
        }
        let text = said("part_restored");
        assert!(!text.contains("the site is as it was"), "{text}");
        for part in [
            "may be part restored",
            "the backup of 2026-12-20 01:00",
            "restore-pending.x-1",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }
}
