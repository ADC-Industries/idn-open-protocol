//! What each side offers the other: the catalogue sent, offers taken in, outputs made for the far side's sources.

use super::choice::Takes;
use super::*;
use idn_open_protocol::discovery::{Source, split_full_name};

/// The catalogue of `found`, each with the Discovery Server it was found on (`None`:
/// mDNS). One source may be found twice: on the Discovery Server and on mDNS; the first
/// kept, with where it was found. Those of `groups`, not routing, and not offered here on
/// behalf of the far side (`offered`; names compared without case).
pub(super) fn catalogue_of(
    found: impl IntoIterator<Item = (Option<String>, Source)>,
    offered: &HashSet<String>,
    groups: &[String],
) -> Catalogue {
    let offered: HashSet<String> = offered.iter().map(|n| n.to_lowercase()).collect();
    let mut seen = HashSet::new();
    let mut now = Catalogue::new();
    for (server, s) in found {
        let key = s.name.to_lowercase();
        if s.routing || offered.contains(&key) || !groups_match(&s.groups, groups) {
            continue;
        }
        if seen.insert(key) {
            let at = s.socket_addr().map(|a| a.to_string());
            now.insert(
                s.name,
                Listed {
                    groups: s.groups,
                    at,
                    server,
                },
            );
        }
    }
    now
}

/// A source in the far side's catalogue.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct FarSource {
    /// `HOST (name)`.
    pub name: String,
    pub groups: Vec<String>,
    /// Its address at the far end.
    pub to: Option<SocketAddr>,
}

impl FarSource {
    fn of(v: &Value) -> Option<FarSource> {
        let name = v["name"].as_str().filter(|n| n.len() <= FAR_NAME_MOST)?;
        split_full_name(name)?;
        let mut groups: Vec<String> = v["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect();
        if groups.iter().map(|g| g.len() + 1).sum::<usize>() > FAR_GROUPS_MOST {
            return None;
        }
        if groups.is_empty() {
            groups.push("public".to_owned());
        }
        Some(FarSource {
            name: name.to_owned(),
            groups,
            to: v["addr"].as_str().and_then(|a| a.parse().ok()),
        })
    }

    /// The publisher it is offered by here: one for each host and its groups.
    fn publisher(&self) -> Option<String> {
        let (host, _) = split_full_name(&self.name)?;
        Some(format!("{host}\n{}", self.groups.join(",")))
    }
}

/// The sources of the far side's catalogue `list` taken here, at most `most`, and how many
/// aren't: those offered already (`have`) first, so a new one never pushes out one in use.
pub(super) fn taken(
    list: &[Value],
    have: impl Fn(&str) -> bool,
    most: usize,
) -> (Vec<FarSource>, usize) {
    let mut names = HashSet::new();
    let mut all: Vec<FarSource> = list
        .iter()
        .filter_map(FarSource::of)
        .filter(|s| names.insert(s.name.to_lowercase()))
        .collect();
    all.sort_by_key(|s| !have(&s.name));
    all.truncate(most);
    let left = list.len() - all.len();
    (all, left)
}

/// The names (in lower case) of the sources `found` here that aren't this machine's offers
/// for a far side (`offered`).
pub(super) fn names_here(
    found: impl IntoIterator<Item = Source>,
    offered: &HashSet<String>,
) -> HashSet<String> {
    let offered: HashSet<String> = offered.iter().map(|n| n.to_lowercase()).collect();
    found
        .into_iter()
        .map(|s| s.name.to_lowercase())
        .filter(|n| !offered.contains(n))
        .collect()
}

impl Session {
    /// This side's sources that may cross (from each of `browsers`, with the Discovery
    /// Server each asks), when the list changed.
    pub(super) fn send_catalogue(&self, browsers: &[(Option<String>, Arc<Browser>)]) {
        let offered = offered_names();
        let found = browsers
            .iter()
            .flat_map(|(server, b)| b.sources().into_iter().map(move |s| (server.clone(), s)));
        let now = catalogue_of(found, &offered, &self.settings.groups);
        let mut last = self.catalogue.lock_ok();
        if *last != now {
            let list: Vec<Value> = now
                .iter()
                .map(|(n, l)| json!({"name": n, "groups": l.groups, "addr": l.at}))
                .collect();
            *last = now;
            drop(last);
            self.send_ctl(json!({"t": "catalogue", "sources": list}));
        }
    }

    /// The far side's catalogue: offer each source here, drop those gone.
    pub(super) fn offer(&self, list: Vec<Value>) {
        let mut far = self.far.lock_ok();
        let far = &mut *far;
        let (now, left) = {
            let offers = self.offers.lock_ok();
            taken(
                &list,
                |n| offers.contains_key(n),
                self.settings.sources_most,
            )
        };
        far.list = now;
        // (Said once, not at each catalogue: the far end sends one whenever it likes.)
        if left > 0 && far.left_out == 0 {
            log(&format!(
                "{left} of {}'s {} sources aren't offered here: at most {} of one link are, with names of a usual length",
                self.conn.peer_name,
                list.len(),
                self.settings.sources_most
            ));
        }
        far.left_out = left;
        let gone: Vec<(String, Offer)> = {
            let now: HashMap<&str, &FarSource> =
                far.list.iter().map(|s| (s.name.as_str(), s)).collect();
            let mut offers = self.offers.lock_ok();
            let mut gone = Vec::new();
            for (name, o) in offers.iter_mut() {
                match now.get(name.as_str()) {
                    // Known: its address may be another one now.
                    Some(s) if s.groups == o.groups => o.moved(s.to),
                    // Gone, or in other groups: its output is made anew then.
                    _ => gone.push(name.clone()),
                }
            }
            gone.iter().filter_map(|n| offers.remove_entry(n)).collect()
        };
        for (name, o) in &gone {
            // The far end ends its streams, and with them what still holds the output.
            // (Not told, it went on sending into the old output, and took no new
            // subscription for the source once it was back.)
            if o.subscribed {
                self.send_ctl(json!({"t": "unsubscribe", "source": name}));
            }
            far.leaving.insert(name.clone(), Arc::downgrade(&o.output));
        }
        drop(gone);
        // The publishers nothing of it goes by now. (Kept, each new host's name was one more
        // for as long as the link lasted.)
        let used: HashSet<String> = far.list.iter().filter_map(FarSource::publisher).collect();
        let unused: Vec<Publisher> = {
            let mut ps = self.publishers.lock_ok();
            let gone: Vec<String> = ps.keys().filter(|k| !used.contains(*k)).cloned().collect();
            gone.iter().filter_map(|k| ps.remove(k)).collect()
        };
        drop(unused);
        self.take_offers(far);
    }

    /// Offers those of the far side's sources that aren't yet: new ones, those that
    /// couldn't be, and those back whose old output is gone now.
    pub(super) fn take_offers(&self, far: &mut Far) {
        far.leaving.retain(|_, o| o.strong_count() > 0);
        // The names of the sources found here, looked at once there is one to offer.
        let mut here: Option<HashSet<String>> = None;
        for s in &far.list {
            let waits = far
                .failed
                .get(&s.name)
                .is_some_and(|t| t.elapsed() < OFFER_AGAIN);
            if waits
                || far.leaving.contains_key(&s.name)
                || self.offers.lock_ok().contains_key(&s.name)
            {
                continue;
            }
            // A source found here has the name: the far side's isn't offered beside it.
            // (Receivers here could have taken the one for the other.)
            let here = here.get_or_insert_with(|| self.names_here());
            let output = if here.contains(&s.name.to_lowercase()) {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a source here has this name",
                ))
            } else {
                // (`offers` not locked meanwhile: a server's name looked up may take seconds.)
                self.output_for(s)
            };
            match output {
                Ok(output) => {
                    if far.failed.remove(&s.name).is_some() {
                        self.refusals.lock_ok().over(&s.name);
                    }
                    let mut offers = self.offers.lock_ok();
                    // (Ended meanwhile: the session has let go of its offers already.)
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    offers.insert(s.name.clone(), Offer::new(output, s.groups.clone(), s.to));
                }
                Err(e) => {
                    let (why, now) = (format!("can't be offered: {e}"), Instant::now());
                    self.refusals.lock_ok().said(&s.name, &why, now);
                    if far.failed.insert(s.name.clone(), now).is_none() {
                        log(&format!("can't offer {}: {e}; tried again", s.name));
                    }
                }
            }
        }
        let list = &far.list;
        far.failed.retain(|n, _| list.iter().any(|s| s.name == *n));
    }

    /// The names of the sources this side's browsers list from elsewhere.
    fn names_here(&self) -> HashSet<String> {
        let browsers = self.browsers.lock_ok().clone();
        names_here(
            browsers.iter().flat_map(|(_, b)| b.sources()),
            &offered_names(),
        )
    }

    /// While the link runs: starts the browsers that don't run yet, and offers what
    /// couldn't be. (A browser that couldn't start once was left out for as long as the
    /// link lasted, and this side's sources never crossed.)
    pub(super) fn tend(&self) {
        let wanted = self.settings.browser_configs().len();
        let mut wait = Backoff::new(START_AGAIN.0, START_AGAIN.1);
        let mut next = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            if self.browsers.lock_ok().len() < wanted && Instant::now() >= next {
                self.start_browsers();
                next = Instant::now() + wait.next();
            }
            self.take_offers(&mut self.far.lock_ok());
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Starts those of the browsers that don't run; why one can't goes into the status,
    /// and once into the log.
    pub(super) fn start_browsers(&self) {
        let mut failed = None;
        for c in self.settings.browser_configs() {
            let server = c.discovery_server.clone();
            if self.browsers.lock_ok().iter().any(|(s, _)| *s == server) {
                continue;
            }
            match idn_open_protocol::discovery::shared(c) {
                Ok(b) => {
                    let mut all = self.browsers.lock_ok();
                    all.push((server, b));
                    // (The server's first: the catalogue keeps where a source is found first.)
                    all.sort_by_key(|(s, _)| s.is_none());
                }
                Err(e) => {
                    failed = Some(format!(
                        "sources here aren't found on {}: {e}",
                        server.as_deref().unwrap_or("mDNS")
                    ));
                }
            }
        }
        let was = std::mem::replace(&mut *self.no_browser.lock_ok(), failed.clone());
        match (failed, was) {
            (Some(why), None) => log(&format!("{why}; tried again")),
            (None, Some(_)) => log("sources here are found again"),
            _ => {}
        }
    }

    pub(super) fn output_for(&self, s: &FarSource) -> io::Result<FarOutput> {
        let (host, name) =
            split_full_name(&s.name).ok_or_else(|| io::Error::other("not a source's name"))?;
        let groups = s.groups.clone();
        let key = s
            .publisher()
            .ok_or_else(|| io::Error::other("not a source's name"))?;
        let p = {
            let mut ps = self.publishers.lock_ok();
            match ps.get(&key) {
                Some(p) => p.clone(),
                None => {
                    let p = Publisher::new(PublisherConfig {
                        host_name: Some(host.to_owned()),
                        discovery_server: self.settings.discovery_server.clone(),
                        // On mDNS as well as the server, where this machine's programs
                        // look (`mdns_too`); else the publisher's own choice.
                        mdns: self.settings.mdns_too.then_some(true),
                        secure: Some(self.settings.secure.clone()),
                        groups,
                        ..Default::default()
                    })?;
                    ps.insert(key, p.clone());
                    p
                }
            }
        };
        let mut cfg = OutputConfig::new(name);
        // Receivers here that decode the link's stream get it as it is, whichever codec it is
        // in (an output passes on compressed pictures it couldn't encode itself, too).
        let ff: Arc<dyn EncoderFactory> = self.ff.clone();
        cfg.codec = Some(idn_open_protocol::codec::CodecOutput::new(ff))
            .filter(|c| !c.encoder.codecs().is_empty());
        // (The name held before the output is announced.)
        let held = OfferedName::hold(&s.name);
        Ok(FarOutput {
            output: Output::new(&p, cfg)?,
            _name: held,
        })
    }

    /// Asks for far sources someone here receives; lets go of those no one has for 10 s.
    pub(super) fn use_offers(&self) {
        let mut offers = self.offers.lock_ok();
        let mut msgs = Vec::new();
        for (name, o) in offers.iter_mut() {
            // The receivers' tally and metadata back to the real source (§N.14.2).
            if o.subscribed {
                let t = o.output.tally();
                if t != o.tally {
                    o.tally = t;
                    msgs.push(
                        json!({"t": "tally", "source": name, "program": t.0, "preview": t.1}),
                    );
                }
                for (_, xml) in o.output.recv_metadata() {
                    msgs.push(json!({"t": "meta", "source": name, "xml": xml}));
                }
            }
            // A direct feed that ended: failed (the link's copy then) or stopped.
            if o.direct
                .as_ref()
                .is_some_and(|d| d.stop.load(Ordering::Relaxed))
            {
                o.direct = None;
            }
            // One started beside the link's copy gets pictures: the copy ends, and the feed
            // goes on in its place once its streams have.
            if o.subscribed
                && let Some(d) = &o.direct
                && d.ready.load(Ordering::Relaxed)
            {
                d.alone.store(true, Ordering::Relaxed);
                o.subscribed = false;
                o.unused_since = None;
                msgs.push(json!({"t": "unsubscribe", "source": name}));
            }
            if o.output.receivers() > 0 {
                o.unused_since = None;
                if o.direct.is_none()
                    && let Some(to) = o.to
                    && self.direct_wanted()
                    && o.direct_failed.lock_ok().over(o.subscribed, Instant::now())
                {
                    o.direct = Some(self.start_direct(name, to, o));
                    continue;
                }
                if o.direct.is_none()
                    && !o.subscribed
                    && o.retry_at.is_none_or(|t| Instant::now() >= t)
                {
                    o.subscribed = true;
                    o.retry_at = None;
                    msgs.push(json!({"t": "subscribe", "source": name}));
                    // (With it, so that the first pictures come as they are wanted.)
                    if self.far_wants.load(Ordering::Relaxed) {
                        msgs.push(Takes::here(&*self.ff).want(name));
                    }
                }
            } else if let Some(d) = o.direct.take() {
                // No one here any more: the direct feed ends at once (it costs the far
                // machine's upload, not the link's).
                d.stop.store(true, Ordering::Relaxed);
            } else if o.subscribed {
                let t = *o.unused_since.get_or_insert_with(Instant::now);
                if t.elapsed() > Duration::from_secs(10) {
                    o.subscribed = false;
                    o.unused_since = None;
                    msgs.push(json!({"t": "unsubscribe", "source": name}));
                }
            }
        }
        drop(offers);
        for m in msgs {
            self.send_ctl(m);
        }
    }
}
