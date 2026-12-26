//! The Node's own threads: the Site Manager side (§N.11) and the once-a-second watch.

use super::alerts::Way;
use super::*;

/// A report's text without what changes at every read with nothing having happened: the
/// [`RUNNING_NUMBERS`] and the site clock's `<map>` of site time (these made an idle Node
/// send its whole report every 2 s; they go with the 30 s report, or with a change). For
/// telling whether a report is worth sending again, not for sending.
fn without_running_numbers(xml: &str) -> String {
    let mut out = xml.to_owned();
    for name in RUNNING_NUMBERS {
        let attr = format!(" {name}=\"");
        let attr = attr.as_str();
        while let Some(at) = out.find(attr) {
            let from = at + attr.len();
            let Some(len) = out[from..].find('"') else {
                break;
            };
            out.replace_range(at..from + len + 1, "");
        }
    }
    while let Some(at) = out.find("<map ") {
        let Some(len) = out[at..].find('>') else {
            break;
        };
        out.replace_range(at..at + len + 1, "");
    }
    out
}

impl NodeCore {
    /// A remote-support request over the trust connection (`<remote kind="…">` inside
    /// `idn_node_set`, idn-site-manager.md §SM.10.7): handed to remote support, which
    /// answers on `e` when done (true); anything else is the caller's (false). Without
    /// remote support running (the link's modules off in this Node) it is answered as
    /// an error at once.
    pub(super) fn remote_request(
        &self,
        m: &Element,
        e: &Arc<idn_open_protocol::trust::Enrollment>,
    ) -> bool {
        let Some(r) = m.child("remote") else {
            return false;
        };
        // A direct link's offer for a source here (idn-link.md §L.4.6): every Node takes
        // it, with or without remote support or a link.
        if r.attr("kind") == Some(crate::link::punch::DIRECT_OFFER) {
            let (id, payload, e) = (
                m.attr("id").unwrap_or("0").to_owned(),
                r.text.clone().into_bytes(),
                e.clone(),
            );
            crate::link::client::runtime().spawn(async move {
                let (status, answer) = crate::link::direct::offered(&payload).await;
                e.send_to_authority(&crate::link::remote::trust_answer(&id, status, &answer));
            });
            return true;
        }
        let remote = self
            .remote_support
            .lock_ok()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        match remote {
            Some(r) => r.serve_trust(m, e.clone()),
            None => {
                e.send_to_authority(&crate::link::remote::trust_answer(
                    m.attr("id").unwrap_or("0"),
                    crate::link::wire::ST_ERROR,
                    &crate::refused::link_payload(
                        crate::refused::Code::NotRunning
                            .why("remote support isn't running in this machine's IDN Node"),
                    ),
                ));
            }
        }
        true
    }
}

/// The Site Manager side (§N.11): the report when something changed (at most every 2 s)
/// or every 30 s; settings it sends; and, with no server set, looking for a site.
pub(super) fn site_loop(weak: std::sync::Weak<NodeCore>) {
    let (mut last, mut sent_at, mut was_connected) = (String::new(), Instant::now(), false);
    let mut next_search = Instant::now();
    // Crash reports sent since the start (by name), when the folder was last looked at,
    // and whether a `.sent` that couldn't be written was said.
    let mut crashes_sent: BTreeMap<String, Instant> = BTreeMap::new();
    let mut crashes_looked: Option<Instant> = None;
    let mut sent_mark_said = false;
    // The alerts on their way to the Site Manager.
    let mut alerts = super::alerts::Outgoing::default();
    let mut alerts_link = super::alerts::OverLink::default();
    // Remembered sites (§N.43): the active one's record kept up to date every 2 s, and the
    // auto-switch's next look at the network and since when the active site is out of reach.
    // (Not a time before now: on a machine just started there is none, and the loop's
    // thread ended there.)
    let mut settled: Option<Instant> = None;
    let mut next_switch_look = Instant::now();
    let mut unreachable: Option<Instant> = None;
    // The membership the report went to: a new one (a site switched to, §N.43) is sent
    // the report at once, as a new connection is (it waited up to 30 s, the site showing
    // the machine offline).
    let mut last_member: usize = 0;
    // The network devices' changes being answered on threads of their own (below): this
    // Node's, not the process's (two Nodes in one process, as tests run them, shared them).
    let asking = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settings_asking = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Crash reports already in the folder (the Node's own, copied at its start) noted with
    // the site active now; each one kept later is noted as it is kept.
    if let Some(core) = weak.upgrade() {
        core.tag_crashes();
    }
    loop {
        let Some(core) = weak.upgrade() else { return };
        if core.stop.load(Ordering::Relaxed) {
            return;
        }
        // The site's file channel, once enrolled (§N.25).
        core.ensure_channel();
        if settled.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            settled = Some(Instant::now());
            core.take_up_settings();
            core.take_up_routes();
            // (Not while the settings can't be read: which site is the active one isn't
            // known, and the slots of the others would be tidied by a guess.)
            if core.settings_known().is_ok() {
                core.settle_site();
                core.auto_switch_turn(&mut next_switch_look, &mut unreachable);
            }
        }
        // A site found on the network and asked: kept once it approves, else forgotten.
        core.follow_trial_site();
        // Settings from the Site Manager: answered at once.
        if let Some(e) = core.enrollment() {
            let member = Arc::as_ptr(&e) as usize;
            if member != last_member {
                last_member = member;
                was_connected = false;
            }
            // (Remote support's requests are answered on the link's runtime, a session's
            // start waiting for the person at the machine: idn-site-manager.md §SM.10.7.)
            if let Some(m) = e
                .next_node_set(Duration::from_millis(500))
                .filter(|m| !core.remote_request(m, &e))
            {
                // Answered on the connection it came on: a new name restarts the
                // membership, and the new one isn't connected yet.
                // A change to the network's devices waits on them (seconds, for the pool):
                // on a thread of its own, this loop's reports and other settings going on
                // meanwhile; four at most at once, more answered here. A device's settings
                // (R.32 stage 2: a rate change holds its place ~27 s, a read 4-6 s) have
                // two places of their own, so they never make the matrix's subscriptions
                // and the pool's routes "busy".
                let op = m
                    .children_named("netaudio_do")
                    .next()
                    .map(|d| d.attr("op").unwrap_or("").trim().to_owned());
                let slow = op.is_some();
                let (places, most): (Arc<std::sync::atomic::AtomicUsize>, usize) =
                    if op.as_deref().is_some_and(|o| {
                        o == "read_settings"
                            || idn_aoip_device::writes::Command::from_op(o).is_some()
                    }) {
                        (settings_asking.clone(), 2)
                    } else {
                        (asking.clone(), 4)
                    };
                if slow && places.fetch_add(1, Ordering::Relaxed) < most {
                    let (core2, e2) = (core.clone(), e.clone());
                    // (Kept here too: answered "busy" when no thread starts;
                    // moved into the closure, no answer at all.)
                    let id = m.attr("id").unwrap_or("0").to_owned();
                    let given_back = places.clone();
                    let spawned = std::thread::Builder::new()
                        .name("idn-node-netaudio".into())
                        .spawn(move || {
                            // Given back however it ends (a panic kept the
                            // place; after four, every change was "busy" until a restart).
                            struct Done(Arc<std::sync::atomic::AtomicUsize>);
                            impl Drop for Done {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::Relaxed);
                                }
                            }
                            let _done = Done(given_back);
                            let reply = core2.apply_node_set(&m, &e2);
                            e2.send_to_authority(&reply);
                        });
                    if spawned.is_err() {
                        places.fetch_sub(1, Ordering::Relaxed);
                        e.send_to_authority(&busy(&id));
                    }
                } else if slow {
                    // One more than its places at once: not here (it would hold this
                    // loop's reports for seconds), "busy", to be asked again.
                    places.fetch_sub(1, Ordering::Relaxed);
                    e.send_to_authority(&busy(m.attr("id").unwrap_or("0")));
                } else {
                    let reply = core.apply_node_set(&m, &e);
                    e.send_to_authority(&reply);
                }
                // On to the report, alerts and crash reports all the same: a Site Manager
                // asking every 250 ms (an open matrix's levels) kept the wait above from
                // ever running out, and this Node's reports stopped.
            }
            let connected = matches!(e.state(), TrustState::Enrolled { connected: true });
            // (The report made only when it may be due: at most every 2 s.)
            if connected && (sent_at.elapsed() >= Duration::from_secs(2) || !was_connected) {
                let r = core.report();
                // (The routes' "sound arriving" counts as a change only while a matrix
                // watches: with speech it came and went every few seconds, and every Node
                // resent its whole report every 2 s.)
                // (And the site clock's running numbers (its offset, delay, jitter and the
                // map of site time, new at every read) count as a change only while a
                // matrix watches: with them an idle Node sent its whole report, ~3.8 KB,
                // every 2 s for good (a lab check). The clock's state, leader and settings
                // still count.)
                let x = if core.matrix_watching() {
                    r.to_xml()
                } else {
                    without_running_numbers(&r.to_xml().replace(" sig=\"1\"", ""))
                };
                let due =
                    x != last || sent_at.elapsed() >= Duration::from_secs(30) || !was_connected;
                if due {
                    e.send_to_authority(&super::status_of::with_load(r));
                    last = x;
                    sent_at = Instant::now();
                }
            }
            // Alerts, as they come (idn-site-manager.md §SM.7.1), over the trust connection,
            // or over the machine's link while there is none; on a new connection those sent
            // just before the last one was lost go again first. (A machine reached over the
            // link alone kept them all for ever.)
            let s = core.settings();
            let way = Way::now(connected, || core.link_connected(&s));
            if alerts.goes(way, connected && !was_connected, Instant::now()) {
                alerts_link = Default::default();
            }
            match way {
                Way::None => {}
                Way::Trust => {
                    let site = e.site_options().map(|s| s.0).unwrap_or_default();
                    let there = || matches!(e.state(), TrustState::Enrolled { connected: true });
                    alerts.send(&core.alerts, &site, there, |m| e.send_to_authority(m));
                }
                // (No membership, a revoked one say: nobody to tell.)
                Way::Link => {
                    if let (Some((site, _)), Some(slot)) = (e.site_options(), &s.site)
                        && alerts_link.may_try(Instant::now())
                    {
                        let there = || core.link_connected(&s);
                        alerts.send(&core.alerts, &site, there, |m| {
                            let kind = idn_link::alert::KIND;
                            let answer = core.ask_site(slot, kind, m.to_xml().into_bytes());
                            alerts_link.answered(answer, Instant::now(), |t| core.log(t))
                        });
                    }
                }
            }
            // Crash reports, at the first chance (§N.16): the folder looked at on a new
            // connection, when one was kept, and every minute.
            let look = connected
                && (!was_connected
                    || core.crash_kept()
                    || crashes_looked.is_none_or(|t| t.elapsed() >= CRASHES_LOOK_EVERY));
            if look {
                let batch = core.crashes_to_send(!was_connected, &crashes_sent);
                // (A full batch: the rest at the next pass.)
                crashes_looked = (batch.len() < CRASHES_AT_ONCE).then(Instant::now);
                for p in batch {
                    let name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_owned();
                    let text = idn_open_protocol::diag::tail(&p, 256 << 10)
                        .map(|t| t.0)
                        .unwrap_or_default();
                    // crash-<program>-<date>-<time>-<pid>.txt: a program's name has hyphens.
                    let app = name
                        .trim_start_matches("crash-")
                        .trim_end_matches(".txt")
                        .rsplitn(4, '-')
                        .nth(3)
                        .unwrap_or("")
                        .to_owned();
                    e.send_to_authority(
                        &Element::new("idn_node_crash")
                            .with_attr("name", &name)
                            .with_attr("app", &app)
                            .with_text(&text),
                    );
                    crashes_sent.insert(name, Instant::now());
                    if let Err(err) = std::fs::write(p.with_extension("sent"), b"")
                        && !std::mem::replace(&mut sent_mark_said, true)
                    {
                        core.log(&format!(
                            "crash reports: can't mark {} as sent ({err}); kept as sent in memory",
                            p.display()
                        ));
                    }
                }
            }
            was_connected = connected;
        } else {
            drop(core);
            std::thread::sleep(Duration::from_millis(500));
            let Some(core) = weak.upgrade() else { return };
            // No server: look for a Site Manager (§N.11.4); and for the active site's when
            // it is reached over the link only (§N.43.1), to reach it on the LAN too.
            let s = core.settings();
            if s.server.is_none()
                && (core.auto_site_on(&s) || core.link_only_site(&s))
                && core.trial_site().is_none()
                && (Instant::now() >= next_search || core.search_now.swap(false, Ordering::Relaxed))
            {
                next_search = Instant::now() + Duration::from_secs(30);
                let found = idn_open_protocol::discovery::site::find_sites(Duration::from_secs(2));
                core.note_seen(&found);
                // A machine that remembers sites joins a new one only when told (§N.43.2):
                // the auto-switch picks among the remembered.
                let remembers = core.remembered_sites().iter().any(|x| x.joined);
                if core.adopt_lan(&found) {
                    // The active site, reached over the link, found here: its certificate
                    // opens the trust connection; nothing asked (§N.43.1).
                } else if remembers || !core.auto_site_on(&s) {
                    // (Listed for the panel all the same.)
                } else if found.len() == 1 && core.remembers_ca(&found[0].ca) {
                    // A site with a slot here already (a token join just made): never
                    // asked to join it on the LAN as well.
                } else if found.len() == 1 {
                    let site = &found[0];
                    core.log(&format!(
                        "found the site {} at {} (CA {}…); asking to join (its address kept once it approves)",
                        site.name,
                        site.server(),
                        // (By characters: the announced value is anyone's text, and a byte cut
                        // through a character panicked the site loop for good.)
                        site.ca.chars().take(16).collect::<String>()
                    ));
                    core.try_site(site.server(), site.name.clone());
                } else if found.len() > 1 {
                    core.log(&format!(
                        "found {} sites on the network; choose one in the panel",
                        found.len()
                    ));
                }
                *core.sites.lock_ok() = found;
            }
        }
    }
}

/// How often the crash reports' folder is looked at for reports not sent yet (a report
/// kept here is looked for at once).
const CRASHES_LOOK_EVERY: Duration = Duration::from_secs(60);
/// Crash reports sent at most at one pass.
pub(super) const CRASHES_AT_ONCE: usize = 20;

/// The answer to a change to the network's devices this Node can't take now.
fn busy(id: &str) -> Element {
    Element::new("idn_node_set_result")
        .with_attr("id", id)
        .with_attr("ok", "false")
        .with_attr(
            "error",
            "busy with other network audio changes: try again in a moment",
        )
}

/// Once a second: tells programs when the identity, the options or the directory changed,
/// and logs state changes.
pub(super) fn watch(weak: std::sync::Weak<NodeCore>) {
    let (mut last_id, mut last_state) = (String::new(), String::new());
    let mut site_told = SiteTold::default();
    let mut last_clock: Option<(idn_open_protocol::node::clock::ClockInfo, Instant)> = None;
    // A clock that couldn't start (no network yet, no multicast route) tried again: after
    // 10 s, then twice as long each time up to 5 min (it waited for a change
    // of settings).
    let mut clock_retry: Option<(Instant, Duration)> = None;
    let mut clock_waits =
        idn_common::backoff::Backoff::new(Duration::from_secs(10), Duration::from_secs(300));
    // The problems' watch (§N.41.3): since when the Site Manager hasn't been reached, and
    // whether the clock was ever locked (a lock lost is an event; one starting isn't).
    let mut unreachable_since: Option<Instant> = None;
    let mut ports_looked = Instant::now();
    let (mut clock_was_locked, mut clock_said) = (false, false);
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(core) = weak.upgrade() else { return };
        if core.stop.load(Ordering::Relaxed) {
            return;
        }
        let failed = core.clock.lock_ok().2.is_some();
        match (&mut clock_retry, failed) {
            (_, false) => {
                clock_retry = None;
                clock_waits.reset();
            }
            (None, true) => clock_retry = Some((Instant::now(), clock_waits.next())),
            (Some((since, wait)), true) if since.elapsed() >= *wait => {
                *since = Instant::now();
                *wait = clock_waits.next();
                core.restart_clock();
            }
            _ => {}
        }
        // (The automatic protocol's choice, idn-clock.md §C.8.)
        core.clock_auto_tick();
        core.clock_ports_tick(&mut ports_looked);
        core.clock_interface_tick();
        core.clock_leader_tick();
        let id = core.identity();
        let state = format!(
            "{} {}",
            id.attr("state").unwrap_or(""),
            id.attr("code").or(id.attr("error")).unwrap_or("")
        );
        if state != last_state {
            core.log(&format!("site: {}", state.trim()));
            last_state = state;
        }
        let x = id.to_xml();
        if x != last_id {
            // The machine's rate and video settings to senders and receivers in this
            // process (a host's, the Node's own routers), as programs elsewhere hear them
            // from the identity. (Not once it is stopping: its end clears them.)
            if !core.stop.load(Ordering::Relaxed) {
                idn_open_protocol::node::rate::set_here(&id);
                idn_open_protocol::node::video::set_here(&id);
            }
            let _ = core.events.send(x.clone());
            last_id = x;
        }
        // The clock to programs (idn-clock.md §C.3): when its state changes, when the
        // mapping they have would be over 1 µs off, and at least every 10 s.
        let ce = core.clock_element();
        let now = idn_open_protocol::node::clock::ClockInfo::from_element(&ce);
        let send = match &last_clock {
            None => true,
            Some((was, at)) => {
                let mono = idn_open_protocol::ptp::mono_ns();
                let off = match (was.mapping, now.mapping) {
                    (Some(a), Some(b)) => (a.site(mono) - b.site(mono)).abs() > 1_000,
                    (a, b) => a.is_some() != b.is_some(),
                };
                off || was.state != now.state
                    || was.locked != now.locked
                    || was.grandmaster != now.grandmaster
                    || at.elapsed() >= Duration::from_secs(10)
            }
        };
        // (Not once it is stopping: its end clears the clock.)
        if send && !core.stop.load(Ordering::Relaxed) {
            // Senders and receivers in this process (a host's, the Node's own routers):
            // site time without a connection to itself.
            idn_open_protocol::node::clock::set_here(now.clone());
            let _ = core.events.send(ce.to_xml());
            last_clock = Some((now.clone(), Instant::now()));
        }
        // The problems now, and their events (§N.41.3).
        {
            let st = id.attr("state").unwrap_or("").to_owned();
            // A site reached by the link only has no trust connection to wait for: its
            // Site Manager answers while the link is up.
            let by_link = core.link_only_site(&core.settings())
                && core.link_now().is_some_and(|l| l.connected);
            let enrolled_off = st == "enrolled" && id.attr("connected") != Some("true") && !by_link;
            match (enrolled_off, unreachable_since) {
                (true, None) => unreachable_since = Some(Instant::now()),
                (false, Some(_)) => unreachable_since = None,
                _ => {}
            }
            let seen = super::problems::Seen {
                member: matches!(st.as_str(), "revoked" | "denied")
                    .then(|| core.member_of())
                    .flatten(),
                state: st,
                code_left: id.attr("code_left").and_then(|v| v.parse().ok()),
                error: id.attr("error").unwrap_or("").to_owned(),
                unreachable_for: unreachable_since.map(|t| t.elapsed()),
                sites_found: core.sites_found().len(),
                server_set: core.settings().server.is_some(),
                clock_state: now.state.clone(),
                clock_locked: now.locked,
                settings_unread: core.settings_unread(),
                settings_lost: core.settings_lost(),
                settings_not_taken: core.settings().not_taken(),
                link: core.link_troubles(),
            };
            core.watch_problems(&seen, clock_was_locked, &mut clock_said);
            clock_was_locked |= now.locked;
        }
        // The site's options may not allow a remote session any more that began without
        // asking (its Site Manager reached over the LAN).
        let remote = core
            .remote_support
            .lock_ok()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        if let Some(r) = remote {
            r.end_not_allowed();
        }
        // (Of the site in the identity just sent. Switched since it was read: at the next
        // look, the new identity first.)
        for x in site_told.news(core.site_now(&id)) {
            let _ = core.events.send(x);
        }
    }
}

impl NodeCore {
    /// The site as programs are told of it, while it is the one in the identity `id` they
    /// were given: `None` in no site, or once another is the active one (they take the
    /// options as that identity's site's).
    fn site_now(&self, id: &Element) -> Option<SiteNow> {
        let e = self.enrollment()?;
        let ca = b64(&e.creds()?.anchor.ca_der);
        if id.attr("ca") != Some(ca.as_str()) {
            return None;
        }
        let (site, options) = e.site_options()?;
        Some(SiteNow {
            site,
            options,
            directory: directory_element(&e, "").to_xml(),
        })
    }

    /// Everything programs are told as it changes, as it is now: the identity, the clock,
    /// then the site's options and directory (an empty directory in no site).
    pub(super) fn told_now(&self) -> Vec<String> {
        let id = self.identity();
        let mut out = vec![id.to_xml(), self.clock_element().to_xml()];
        match self.site_now(&id) {
            None => out.push(Element::new("idn_directory_result").to_xml()),
            now => out.extend(SiteTold::default().news(now)),
        }
        out
    }
}

/// The site the Node is in, as its programs are told of it.
struct SiteNow {
    /// Its CA's fingerprint.
    site: String,
    options: Arc<idn_open_protocol::trust::SiteOptions>,
    /// Its directory, as sent.
    directory: String,
}

/// What programs were last told of the site: which one, its options' version and its
/// directory. A version says nothing without its site: another site's may be lower.
#[derive(Default)]
struct SiteTold {
    site: Option<String>,
    options: u64,
    directory: String,
}

impl SiteTold {
    /// The messages that bring programs from what they were told to `now` (`None`: in no
    /// site): the options when they or the site changed, the directory likewise, an empty
    /// one too (its machines are gone); the site left, an empty directory.
    fn news(&mut self, now: Option<SiteNow>) -> Vec<String> {
        let mut out = Vec::new();
        let Some(now) = now else {
            if self.site.is_some() {
                out.push(Element::new("idn_directory_result").to_xml());
            }
            *self = SiteTold::default();
            return out;
        };
        let other = self.site.as_ref() != Some(&now.site);
        if other || now.options.version != self.options {
            out.push(now.options.to_xml());
        }
        if other || now.directory != self.directory {
            out.push(now.directory.clone());
        }
        *self = SiteTold {
            site: Some(now.site),
            options: now.options.version,
            directory: now.directory,
        };
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Programs are told a site's options and directory by site and version together:
    /// after a switch the new site's, whatever its version and with no machine in it yet;
    /// machines gone, an empty directory; the site left, an empty one and all told anew in
    /// the next.
    #[test]
    fn programs_are_told_the_new_sites_options_and_directory() {
        use idn_open_protocol::trust::SiteOptions;
        let empty = Element::new("idn_directory_result").to_xml();
        let machine = Element::new("idn_directory_result")
            .with_child(Element::new("device").with_attr("fp", "ab"))
            .to_xml();
        let options = |version: u64| SiteOptions::from_entries(version, []);
        let now = |site: &str, version: u64, directory: &str| {
            Some(SiteNow {
                site: site.into(),
                options: Arc::new(options(version)),
                directory: directory.into(),
            })
        };
        let mut t = SiteTold::default();
        assert!(t.news(None).is_empty(), "in no site from the start");
        assert_eq!(
            t.news(now("a", 9, &machine)),
            [options(9).to_xml(), machine.clone()]
        );
        assert!(t.news(now("a", 9, &machine)).is_empty(), "nothing new");
        assert_eq!(t.news(now("a", 10, &machine)), [options(10).to_xml()]);
        // Another site, its version lower, no machine known there yet.
        assert_eq!(
            t.news(now("b", 2, &empty)),
            [options(2).to_xml(), empty.clone()]
        );
        // The same version in another site is another document.
        assert_eq!(
            t.news(now("c", 2, &machine)),
            [options(2).to_xml(), machine.clone()]
        );
        // Its machines gone: said.
        assert_eq!(t.news(now("c", 2, &empty)), std::slice::from_ref(&empty));
        // Left, then joined again: all of it told again.
        assert_eq!(t.news(None), std::slice::from_ref(&empty));
        assert!(t.news(None).is_empty(), "once");
        assert_eq!(
            t.news(now("c", 2, &machine)),
            [options(2).to_xml(), machine.clone()]
        );
    }

    /// Two reads of a locked clock a moment apart are the same report; a
    /// change of its state or leader is not.
    #[test]
    fn a_clocks_running_numbers_dont_make_a_new_report() {
        use idn_open_protocol::node::clock::ClockInfo;
        use idn_open_protocol::ptp::{Mapping, State, Status};
        let status = |offset: f64, mono: i64| Status {
            state: State::Slave { locked: true },
            grandmaster: [0, 0x1d, 0xc1, 0xff, 0xfe, 0x12, 0x34, 0x56],
            offset_ns: offset,
            delay_ns: offset * 2.0,
            mapping: Mapping {
                mono_ns: mono,
                site_ns: 1_794_000_000_000_000_000 + mono as i128,
                rate: 1.000_001,
            },
            two_domains: false,
            grandmaster_priority1: 128,
        };
        let report = |s: &Status, jitter: &str| {
            // The machine's running numbers differ at each read too.
            let n = if jitter == "310" { "1" } else { "2" };
            Element::new("idn_node_report")
                .with_attr("uptime_s", &format!("6{n}"))
                .with_attr("cpu_percent", n)
                .with_attr("gpu_percent", n)
                .with_attr("name", "BOOTH")
                .with_child(
                    Element::new("machine")
                        .with_attr("mem_total", "8")
                        .with_attr("mem_free", n),
                )
                .with_child(
                    Element::new("service")
                        .with_attr("id", "display")
                        .with_attr("state", "running")
                        .with_attr("for_s", &format!("1{n}")),
                )
                .with_child(ClockInfo::element(s, 0, (319, 320)).with_attr("jitter_ns", jitter))
                .with_child(Element::new("update"))
                .to_xml()
        };
        let (a, b) = (
            report(&status(120.0, 5_000), "310"),
            report(&status(-85.0, 7_000_000), "296"),
        );
        assert_ne!(a, b);
        assert_eq!(without_running_numbers(&a), without_running_numbers(&b));
        // What is left still says what the clock is and whom it follows.
        let left = without_running_numbers(&a);
        assert!(left.contains("state=") && left.contains("gm=") && left.contains("<update"));
        assert!(!left.contains("offset_ns") && !left.contains("<map"));
        assert!(!left.contains("uptime_s") && !left.contains("mem_free"));
        assert!(
            !left.contains("for_s") && left.contains("state=\"running\""),
            "{left}"
        );
        assert!(left.contains("mem_total=\"8\""), "{left}");
        let mut other = status(120.0, 5_000);
        other.state = State::Slave { locked: false };
        assert_ne!(left, without_running_numbers(&report(&other, "310")));
    }
}
