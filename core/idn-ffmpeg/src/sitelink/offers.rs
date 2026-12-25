//! What each side offers the other: the catalogue sent, offers taken in, outputs made for the far side's sources.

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

impl Session {
    /// This side's sources that may cross (from each of `browsers`, with the Discovery
    /// Server each asks), when the list changed.
    pub(super) fn send_catalogue(&self, browsers: &[(Option<String>, Arc<Browser>)]) {
        let offered = offered_here().lock_ok().clone();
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
        let mut offers = self.offers.lock_ok();
        let mut offered = offered_here().lock_ok();
        let names: HashSet<String> = list
            .iter()
            .filter_map(|s| s["name"].as_str().map(str::to_owned))
            .collect();
        offers.retain(|n, _| {
            let keep = names.contains(n);
            if !keep {
                offered.remove(n);
            }
            keep
        });
        for s in &list {
            let Some(full) = s["name"].as_str() else {
                continue;
            };
            if offers.contains_key(full) {
                continue;
            }
            let Some((host, name)) = split_full_name(full) else {
                continue;
            };
            let groups: Vec<String> = s["groups"]
                .as_array()
                .map(|g| {
                    g.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            match self.output_for(host, name, groups) {
                Ok(output) => {
                    offered.insert(full.to_owned());
                    offers.insert(
                        full.to_owned(),
                        Offer {
                            output: Arc::new(output),
                            to: s["addr"].as_str().and_then(|a| a.parse().ok()),
                            direct: None,
                            direct_failed: Default::default(),
                            tally: (false, false),
                            subscribed: false,
                            unused_since: None,
                            retry_at: None,
                            receiving: Default::default(),
                        },
                    );
                }
                Err(e) => log(&format!("can't offer {full}: {e}")),
            }
        }
    }

    pub(super) fn output_for(
        &self,
        host: &str,
        name: &str,
        groups: Vec<String>,
    ) -> io::Result<Output> {
        let groups = if groups.is_empty() {
            vec!["public".to_owned()]
        } else {
            groups
        };
        let key = format!("{host}\n{}", groups.join(","));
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
        // Receivers here that take H.264/HEVC get the link's stream as it is.
        let ff: Arc<dyn EncoderFactory> = self.ff.clone();
        cfg.codec = Some(idn_open_protocol::codec::CodecOutput::new(ff))
            .filter(|c| c.encoder.codecs().contains(&self.settings.codec));
        Output::new(&p, cfg)
    }

    /// Asks for far sources someone here receives; lets go of those no one has for 10 s.
    pub(super) fn use_offers(&self) {
        let mut offers = self.offers.lock_ok();
        let mut msgs = Vec::new();
        for (name, o) in offers.iter_mut() {
            // The receivers' tally and metadata back to the real source (X.12.3).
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
            if o.direct.as_ref().is_some_and(|d| d.load(Ordering::Relaxed)) {
                o.direct = None;
            }
            if o.output.receivers() > 0 {
                o.unused_since = None;
                if o.direct.is_some() {
                    continue;
                }
                if !o.subscribed
                    && let Some(to) = o.to
                    && self.direct_wanted()
                    && o.direct_failed
                        .lock_ok()
                        .is_none_or(|t| t.elapsed() > direct::DIRECT_RETRY)
                {
                    o.direct = Some(self.start_direct(name, to, o));
                    continue;
                }
                if !o.subscribed && o.retry_at.is_none_or(|t| Instant::now() >= t) {
                    o.subscribed = true;
                    o.retry_at = None;
                    msgs.push(json!({"t": "subscribe", "source": name}));
                }
            } else if let Some(d) = o.direct.take() {
                // No one here any more: the direct feed ends at once (it costs the far
                // machine's upload, not the link's).
                d.store(true, Ordering::Relaxed);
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
