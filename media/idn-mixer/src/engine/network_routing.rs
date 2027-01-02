//! The Routing view's Network tab: the routing matrix (idn-routing.md
//! §A.6) from the desk's own panel, through this machine's IDN Node, which keeps the routes
//! and checks them (as from its own panel): the network's sources onto the desk's inputs,
//! and the desk's outputs onto this machine's receivers.

use super::*;
use idn_open_protocol::xml::Element;

impl Console {
    /// The matrix's meters: this machine's transmitters' levels (§A.15), `{name: [dB, …]}`.
    pub fn routing_levels(&self) -> Result<Value, String> {
        let node = self.node()?;
        let l = node.levels().map_err(|e| format!("the IDN Node: {e}"))?;
        Ok(idn_open_protocol::node::meters::levels_json(&l))
    }

    /// The matrix's data: this machine's transmitters and receivers with their routes, the
    /// network's other sources (for columns of their own), and which receiver and
    /// transmitter are this desk's. An error without an IDN Node.
    ///
    /// - `audio.transmitters`: `[{name, channels, labels, machine, known, origin}]`, and
    ///   `audio.receivers`: `[{name, channels, labels, app, rx_kind, machine, latency_ms,
    ///   routes: [{ch, tx, tx_ch, state, signal, via, cast, transport, playout}]}]`;
    ///   names without the machine's name, channels from 0.
    /// - `desk`: `{receiver, transmitter}`, the desk's own among them. `desk.receiver` is
    ///   the `receiver` a `route` command takes for the desk's inputs.
    /// - `network`: `[{name, channels, found_by}]`, the network's sources by their full names,
    ///   `HOST (name)`, as a route's `tx` takes them (`channels` null when not known).
    ///   `found_by`: `site` (its list has the source) or `local_network` (mDNS; in a site, as the
    ///   list doesn't have the name, and only while `mdns_fallback` is on).
    pub fn routing(&self) -> Result<Value, String> {
        let node = self.node()?;
        let status = node.status().map_err(|e| format!("the IDN Node: {e}"))?;
        let machine = status.attr("name").unwrap_or("").to_owned();
        let mut v = json!({
            "audio": idn_open_protocol::node::routing::matrix_json(&status, &machine),
            "desk": {
                "receiver": self.shared.cfg.name,
                "transmitter": self.shared.out.name(),
            },
        });
        // Sources elsewhere on the network: the browser the desk already runs for its
        // switchers (the same one, while it is held).
        // Their channel counts (§M.28): the site's transmitters as its machines report
        // them, through the Node (none outside a site, or for a source not on a site
        // machine: null).
        let counts: std::collections::HashMap<String, u64> = node
            .request(Element::new("site_transmitters"))
            .map(|r| {
                r.children_named("tx")
                    .filter_map(|t| {
                        Some((
                            t.attr("name")?.to_owned(),
                            t.attr("channels")?.parse().ok()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let network: Vec<Value> =
            idn_open_protocol::discovery::shared(idn_open_protocol::discovery::BrowserConfig {
                interface: None,
                discovery_server: self.shared.cfg.discovery_server.clone(),
                // (With the site's Discovery Server: its sources are listed there only.)
                secure: late_node::secure(&self.shared),
                mdns_fallback: Some(self.shared.mdns_fallback.clone()),
            })
            .map(|b| {
                b.sources_found()
                    .into_iter()
                    .map(|(x, by)| {
                        // (The site's count is of the site's source, not of another by its name.)
                        let channels = match by {
                            FoundBy::Site => counts.get(&x.name),
                            FoundBy::LocalNetwork => None,
                        };
                        json!({"channels": channels, "found_by": by.name(), "name": x.name})
                    })
                    .collect()
            })
            .unwrap_or_default();
        v["network"] = json!(network);
        Ok(v)
    }

    /// Route changes, as the matrix sends them: `{receiver, changes: [{ch, tx, tx_ch}]}`
    /// (`tx` empty: the route cleared; `receiver` a name without its machine's, `tx` a
    /// full source name, `HOST (name)`; channels from 0). Each goes to the Node, which may
    /// refuse one (a machine its site locked).
    pub(super) fn route(&self, v: &Value) -> Result<(), String> {
        let node = self.node()?;
        let receiver = v["receiver"].as_str().unwrap_or("").trim();
        if receiver.is_empty() {
            return Err("receiver: a receiver's name".into());
        }
        let changes = v["changes"].as_array().ok_or("changes: a list")?;
        // Only the desk's own routes: onto its receiver, or from its
        // transmitter onto another; the rest is the Node's and the Site Manager's.
        let ours = receiver == self.shared.cfg.name;
        let current = if ours {
            None
        } else {
            Some(self.routes_of(node, receiver)?)
        };
        let mut checked = Vec::with_capacity(changes.len());
        for c in changes {
            let ch = c["ch"]
                .as_u64()
                .filter(|&n| n < 256)
                .ok_or("each change needs ch, 0 to 255")?;
            let mut e = Element::new("route")
                .with_attr("receiver", receiver)
                .with_attr("ch", &ch.to_string());
            let tx = c["tx"].as_str().unwrap_or("").trim();
            if !ours {
                // Set: from the desk, over nothing or the desk's own; cleared: a route that
                // is from the desk now (another source's route on that channel isn't the
                // desk's to replace).
                let now_from = current
                    .as_ref()
                    .and_then(|r| r.iter().find(|(c, _)| *c == ch))
                    .map(|(_, t)| t.as_str())
                    .unwrap_or("");
                let mine = if tx.is_empty() {
                    self.is_desks_transmitter(now_from)
                } else {
                    self.is_desks_transmitter(tx)
                        && (now_from.is_empty() || self.is_desks_transmitter(now_from))
                };
                if !mine {
                    return Err(format!(
                        "{receiver} channel {}: the desk routes only its own outputs to \
                         other receivers",
                        ch + 1
                    ));
                }
            }
            if !tx.is_empty() {
                let tx_ch = c["tx_ch"]
                    .as_u64()
                    .filter(|&n| n < 256)
                    .ok_or("tx_ch: 0 to 255")?;
                e = e.with_attr("tx", tx).with_attr("tx_ch", &tx_ch.to_string());
            }
            checked.push(e);
        }
        // All checked first, then sent as one request: the Node applies all or none (one
        // at a time, a refusal part-way left a drag run half made).
        let mut all = Element::new("routes");
        for e in checked {
            all = all.with_child(e);
        }
        node.request(all)
            .map_err(|e| format!("the IDN Node: {e}"))?;
        Ok(())
    }

    /// Whether `tx` is this desk's transmitter: its full name, `HOST (Mixer)`, in any case
    /// (another machine's desk called "Mixer" isn't).
    fn is_desks_transmitter(&self, tx: &str) -> bool {
        tx.eq_ignore_ascii_case(self.shared.out.name())
    }

    /// A receiver's routes on this machine: (channel, transmitter).
    fn routes_of(&self, node: &Node, receiver: &str) -> Result<Vec<(u64, String)>, String> {
        let status = node.status().map_err(|e| format!("the IDN Node: {e}"))?;
        let rx = status
            .children_named("audio_rx")
            .find(|x| x.attr("name") == Some(receiver))
            .ok_or_else(|| format!("no receiver {receiver} on this machine"))?;
        Ok(rx
            .children_named("route")
            .filter_map(|r| {
                Some((
                    r.attr("ch")?.parse().ok()?,
                    r.attr("tx").unwrap_or("").to_owned(),
                ))
            })
            .collect())
    }

    /// A receiver's latency on this machine (idn-routing.md §A.12): `{receiver, ms}`, `ms`
    /// null for its program's own.
    pub(super) fn receiver_latency(&self, v: &Value) -> Result<(), String> {
        let node = self.node()?;
        let receiver = v["receiver"].as_str().unwrap_or("").trim();
        if receiver.is_empty() {
            return Err("receiver: a receiver's name".into());
        }
        // The desk's own receiver, or one the desk feeds (the rest are the Node's panel's
        // and the site's).
        if receiver != self.shared.cfg.name
            && !self
                .routes_of(node, receiver)?
                .iter()
                .any(|(_, t)| self.is_desks_transmitter(t))
        {
            return Err(format!(
                "{receiver}: the desk sets the latency of its own receiver and those it feeds"
            ));
        }
        let ms = match &v["ms"] {
            Value::Null => String::new(),
            m => m
                .as_u64()
                .filter(|n| (1..=500).contains(n))
                .ok_or("ms: 1 to 500, or null")?
                .to_string(),
        };
        node.request(
            Element::new("receiver_latency")
                .with_attr("receiver", receiver)
                .with_attr("ms", &ms),
        )
        .map(|_| ())
        .map_err(|e| format!("the IDN Node: {e}"))
    }

    /// Asks the IDN transmitter feeding desk input `input` (from 1) to identify itself for
    /// `seconds` (1 to 60), with three short beeps on its outputs if `tone` and it plays
    /// sound (`identify/1`, idn-extensions.md §E.29). An error in words when nothing
    /// routed feeds the input, or its transmitter isn't connected or doesn't take it; the
    /// tone not while the desk is locked (§M.30).
    pub fn identify_input(&self, input: usize, seconds: u32, tone: bool) -> Result<(), String> {
        check_identify_seconds(seconds)?;
        check_identify_tone(tone, self.locked())?;
        let inputs = self.shared.said.io().0;
        if input == 0 || input > inputs {
            return Err(format!("input: a desk input, 1 to {inputs}"));
        }
        self.node()?;
        let rx = self
            .shared
            .receiver
            .lock_ok()
            .clone()
            .ok_or_else(|| format!("no transmitter on input {input}"))?;
        let tx = rx
            .routes()
            .into_iter()
            .find(|r| usize::from(r.ch) == input - 1)
            .map(|r| r.tx)
            .ok_or_else(|| format!("no transmitter on input {input}"))?;
        let router = self
            .router
            .get()
            .ok_or_else(|| format!("no transmitter on input {input}"))?;
        router.identify(&tx, seconds, tone)
    }

    /// Asks receivers of the desk's output (`output` `None`, `"desk"` as the state's
    /// `listeners` key it, or `""`) or of an output endpoint (its id) to identify themselves for `seconds` (1 to 60), with three short beeps if `tone`
    /// and they play sound (`identify/1`, idn-extensions.md §E.29): the one named
    /// `receiver` (as [`listeners`](Self::listeners) names it), or every one. How many
    /// were asked; an error in words when none could be. The tone only for one named
    /// receiver (not every speaker of an output at one click), and not while the desk is
    /// locked (§M.30).
    pub fn identify_receiver(
        &self,
        output: Option<&str>,
        receiver: Option<&str>,
        seconds: u32,
        tone: bool,
    ) -> Result<usize, String> {
        check_identify_seconds(seconds)?;
        check_identify_tone(tone, self.locked())?;
        if tone && receiver.is_none() {
            return Err("tone: name one receiver".into());
        }
        // `desk` (the desk's own output in the state's `listeners`; no endpoint has that
        // id) and `""` are the desk's own output.
        let output = output.filter(|o| !o.is_empty() && *o != "desk");
        let asked = match output {
            None => self.shared.out.identify_receivers(receiver, seconds, tone),
            Some(id) => self
                .shared
                .endpoints
                .identify_receivers(id, receiver, seconds, tone)
                .ok_or_else(|| format!("no endpoint {id:?}"))?,
        };
        if asked > 0 {
            return Ok(asked);
        }
        let listening: Vec<String> = self
            .listeners()
            .into_iter()
            .filter(|(o, _)| o.as_deref() == output)
            .flat_map(|(_, l)| l.into_iter().map(|r| r.name))
            .collect();
        Err(match receiver {
            Some(r) if !listening.iter().any(|n| n == r) => {
                format!("{r} isn't receiving that output")
            }
            Some(r) => format!("{r}: the receiver doesn't support identify"),
            None if listening.is_empty() => "nothing is receiving that output".into(),
            None => "none of that output's receivers supports identify".into(),
        })
    }

    fn node(&self) -> Result<&Arc<Node>, String> {
        late_node::node(&self.shared)
            .ok_or_else(|| "no IDN Node on this machine: the desk has no network inputs".into())
    }
}

/// An identify request's tone: not while the desk is locked (identify without it is).
fn check_identify_tone(tone: bool, locked: bool) -> Result<(), String> {
    if tone && locked {
        Err("tone: not while the desk is locked".into())
    } else {
        Ok(())
    }
}

/// An identify request's seconds (`identify_input`, `identify_receiver`): 1 to 60.
fn check_identify_seconds(seconds: u32) -> Result<(), String> {
    if (1..=idn_open_protocol::ext::Identify::MAX_SECONDS).contains(&seconds) {
        Ok(())
    } else {
        Err(format!(
            "seconds: 1 to {}",
            idn_open_protocol::ext::Identify::MAX_SECONDS
        ))
    }
}
