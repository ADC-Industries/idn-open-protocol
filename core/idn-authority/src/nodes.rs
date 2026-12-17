//! The IDN Nodes through the authority (idn-node.md §N.11.2, §N.16, idn-site-manager.md §SM.9): their reports,
//! settings, routes, latencies and updates sent to them, crash reports, alerts and logs.

use super::*;

/// The application's way to an IDN Node over the site's link (idn-link.md), for settings
/// sent to one with no trust connection ([`Authority::set_node_link`]).
pub trait NodeLink: Send + Sync {
    /// Sends `msg` (an `idn_node_set` of settings) to the Node `fingerprint` over the link
    /// and waits up to `timeout` for its answer (`idn_node_set_result`: `ok`, `error`).
    /// `NotConnected` when it isn't on the link either.
    fn node_set(&self, fingerprint: &str, msg: &Element, timeout: Duration) -> io::Result<Element>;

    /// Asks the Node `fingerprint` over the link for its report (the `idn_node_report` its
    /// trust connection sends, idn-node.md §N.11.2) and waits up to `timeout` for it.
    /// `NotConnected` when it isn't on the link.
    fn node_report(&self, _fingerprint: &str, _timeout: Duration) -> io::Result<Element> {
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no report over the link",
        ))
    }
}

/// What a read of a Node that reports neither way is told.
const NOT_REPORTING: &str = "that machine isn't reporting now (offline, or no IDN Node)";

/// The `idn_node_set` carrying `settings`.
fn settings_message(settings: &[(&str, &str)]) -> Element {
    let mut e = Element::new("idn_node_set");
    for (k, v) in settings {
        e = e.with_attr(k, v);
    }
    e
}

impl Authority {
    /// The IDN Nodes' latest reports, one per online Node (idn-node.md §N.11.2).
    pub fn node_reports(&self) -> Vec<NodeReport> {
        let st = self.0.sessions.lock_ok();
        st.node_reports
            .values()
            .map(|(fp, r, at, address)| NodeReport {
                fingerprint: fp.clone(),
                report: r.clone(),
                age: at.elapsed(),
                address: *address,
            })
            .collect()
    }

    /// The IDN Node `fingerprint`'s report now: its latest on the trust connection when it
    /// is on one, else asked over the site's link ([`Authority::set_node_link`]) and waited
    /// for up to `timeout` (its `age` then zero, no `address`). `NotConnected` when it
    /// reports neither way.
    pub fn node_report_now(&self, fingerprint: &str, timeout: Duration) -> io::Result<NodeReport> {
        let lan = self
            .node_reports()
            .into_iter()
            .filter(|n| n.fingerprint == fingerprint)
            .min_by_key(|n| n.age);
        if let Some(r) = lan {
            return Ok(r);
        }
        let offline = || io::Error::new(io::ErrorKind::NotConnected, NOT_REPORTING);
        if self.closing() {
            return Err(offline());
        }
        let Some(link) = self.0.node_link.lock_ok().clone() else {
            return Err(offline());
        };
        let report = link.node_report(fingerprint, timeout).map_err(|e| {
            if e.kind() == io::ErrorKind::NotConnected {
                offline()
            } else {
                e
            }
        })?;
        if report.name != idn_open_protocol::node::report::ELEMENT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the machine's answer isn't its report",
            ));
        }
        Ok(NodeReport {
            fingerprint: fingerprint.to_owned(),
            report,
            age: Duration::ZERO,
            address: None,
        })
    }

    /// Whether the IDN Node `fingerprint` is on its trust connection now (it has sent a
    /// report on a connection still open).
    pub fn node_online(&self, fingerprint: &str) -> bool {
        self.0
            .sessions
            .lock_ok()
            .node_reports
            .values()
            .any(|(fp, _, _, _)| fp == fingerprint)
    }

    /// How long since the IDN Node `fingerprint` last reported on a trust connection still
    /// open (its newest report, whichever of its sessions); `None`: it isn't on one. A
    /// session cut off without closing stays listed until TCP gives it up, its report
    /// growing old (the Site Manager doesn't count one silent for long: a lab check).
    pub fn node_report_age(&self, fingerprint: &str) -> Option<Duration> {
        self.0
            .sessions
            .lock_ok()
            .node_reports
            .values()
            .filter(|(fp, _, _, _)| fp == fingerprint)
            .map(|(_, _, at, _)| at.elapsed())
            .min()
    }

    /// Sends settings to the IDN Node `fingerprint` (idn-node.md §N.11.2: attributes
    /// `name`, `interface`, `require`, `lan_password` (an Argon2id hash, empty to turn
    /// its LAN panel off)) and waits up to `timeout` for its answer. Fails if the
    /// machine isn't online or isn't a Node.
    ///
    /// A Node with no trust connection but on the site's link is sent them there, when the
    /// application gave the link's way ([`Authority::set_node_link`]).
    pub fn set_node(
        &self,
        fingerprint: &str,
        settings: &[(&str, &str)],
        timeout: Duration,
    ) -> io::Result<Element> {
        let e = settings_message(settings);
        match self.node_set(fingerprint, e.clone(), timeout) {
            Err(lan) if lan.kind() == io::ErrorKind::NotConnected && !self.closing() => {
                let link = self.0.node_link.lock_ok().clone();
                match link {
                    Some(l) => l.node_set(fingerprint, &e, timeout).map_err(|le| {
                        // Not on the link either: the trust connection's word.
                        if le.kind() == io::ErrorKind::NotConnected {
                            lan
                        } else {
                            le
                        }
                    }),
                    None => Err(lan),
                }
            }
            r => r,
        }
    }

    /// [`Authority::set_node`] on the trust connection only (settings the link carries
    /// its own way).
    pub fn set_node_lan(
        &self,
        fingerprint: &str,
        settings: &[(&str, &str)],
        timeout: Duration,
    ) -> io::Result<Element> {
        self.node_set(fingerprint, settings_message(settings), timeout)
    }

    /// Sets the application's way to the Nodes over the site's link ([`NodeLink`]), for
    /// settings sent to a Node with no trust connection; `None`: none.
    pub fn set_node_link(&self, l: Option<Arc<dyn NodeLink>>) {
        *self.0.node_link.lock_ok() = l;
    }

    /// Sends a command to the IDN Node `fingerprint` on its trust connection
    /// ([`Command`](idn_open_protocol::node::command::Command): identify, restart a service, the logs;
    /// the encoding the link's items share) and waits up to `timeout` for its answer
    /// (`ok`, `error`, and for the logs its `<log>` elements).
    pub fn command_node(
        &self,
        fingerprint: &str,
        c: &idn_open_protocol::node::command::Command,
        timeout: Duration,
    ) -> io::Result<Element> {
        self.node_set(fingerprint, c.node_set(), timeout)
    }

    /// Sends audio route changes to the IDN Node `fingerprint` (idn-routing.md §A.4),
    /// applied together, and waits up to `timeout` for its answer.
    pub fn route_node(
        &self,
        fingerprint: &str,
        changes: &[idn_open_protocol::node::routing::RouteChange],
        timeout: Duration,
    ) -> io::Result<Element> {
        let mut e = Element::new("idn_node_set");
        for c in changes {
            e = e.with_child(c.to_element());
        }
        self.node_set(fingerprint, e, timeout)
    }

    /// A change to the network's devices (roadmap R.32 stage 1b): `<netaudio_do …/>` sent
    /// to the IDN Node `fingerprint`, which makes it; its answer (`ok`, `did` or `error`).
    pub fn netaudio_node(
        &self,
        fingerprint: &str,
        what: Element,
        timeout: Duration,
    ) -> io::Result<Element> {
        self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(what),
            timeout,
        )
    }

    /// Sets (or with `None` clears) a receiver's latency on the IDN Node `fingerprint`
    /// (idn-routing.md §A.12), and waits up to `timeout` for its answer.
    pub fn latency_node(
        &self,
        fingerprint: &str,
        receiver: &str,
        ms: Option<u32>,
        timeout: Duration,
    ) -> io::Result<Element> {
        let l = Element::new("receiver_latency")
            .with_attr("receiver", receiver)
            .with_attr("ms", &ms.map(|m| m.to_string()).unwrap_or_default());
        self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(l),
            timeout,
        )
    }

    /// Sets (or with `None` clears) a receiver's sync-group floor on the IDN Node
    /// `fingerprint` (idn-routing.md §A.14), and waits up to `timeout` for its answer.
    pub fn floor_node(
        &self,
        fingerprint: &str,
        receiver: &str,
        ms: Option<u32>,
        timeout: Duration,
    ) -> io::Result<Element> {
        let f = Element::new("receiver_floor")
            .with_attr("receiver", receiver)
            .with_attr("ms", &ms.map(|m| m.to_string()).unwrap_or_default());
        self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(f),
            timeout,
        )
    }

    /// Sends an update (or a rollback) to the IDN Node `fingerprint` (idn-site-manager.md §SM.9):
    /// `<update …/>` or `<rollback/>`, inside `idn_node_set`; its answer.
    pub fn update_node(
        &self,
        fingerprint: &str,
        what: Element,
        timeout: Duration,
    ) -> io::Result<Element> {
        self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(what),
            timeout,
        )
    }

    pub(super) fn node_set(
        &self,
        fingerprint: &str,
        msg: Element,
        timeout: Duration,
    ) -> io::Result<Element> {
        let stopping = || io::Error::new(io::ErrorKind::NotConnected, "the site is stopping");
        if self.closing() {
            return Err(stopping());
        }
        let (id, writer) = {
            let mut st = self.0.sessions.lock_ok();
            let conns: Vec<u64> = st
                .node_reports
                .iter()
                .filter(|(_, (fp, _, _, _))| fp == fingerprint)
                .map(|(c, _)| *c)
                .collect();
            // Its newest session (the highest id): after a reconnect the old one may stay
            // listed, half open, until keepalive ends it.
            let writer = st
                .online
                .iter()
                .filter(|(_, c, _)| conns.contains(c))
                .max_by_key(|(_, c, _)| *c)
                .map(|(_, _, w)| w.clone());
            let id = st.next_set;
            st.next_set += 1;
            st.node_pending.insert(id, fingerprint.to_owned());
            (id, writer)
        };
        // Whatever happens, no longer waited for (and its answer, if late, not kept).
        struct Done<'a>(&'a Authority, u64);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                let mut st = self.0.0.sessions.lock_ok();
                st.node_pending.remove(&self.1);
                st.node_results.remove(&self.1);
            }
        }
        let _done = Done(self, id);
        let Some(w) = writer else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "that machine isn't online, or doesn't run an IDN Node",
            ));
        };
        let e = msg.with_attr("id", &id.to_string());
        proto::send(&mut *w.lock_ok(), &e.to_xml())?;
        let end = Instant::now() + timeout;
        let (q, cv) = &self.0.events;
        loop {
            // `state` looked at with the events lock not held: `join` takes them the other
            // way round. A wake-up missed between the two is caught
            // by the 100 ms timeout.
            if let Some(r) = self.0.sessions.lock_ok().node_results.remove(&id) {
                return Ok(r);
            }
            // The program stopping it: not waited out (a wait of many seconds kept the
            // site's files open after the stop).
            if self.closing() {
                return Err(stopping());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the machine didn't answer",
                ));
            }
            let g = q.lock_ok();
            // A poisoned lock waits on.
            drop(idn_common::sync::CondvarOk::wait_timeout_ok(
                cv,
                g,
                left.min(Duration::from_millis(100)),
            ));
        }
    }

    /// The crash reports the Nodes sent (idn-node.md §N.16): (device, file name, size,
    /// when it arrived), newest first.
    pub fn crash_reports(&self) -> Vec<(String, String, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        for d in std::fs::read_dir(self.0.dir.join("reports"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let fp = d.file_name().to_string_lossy().into_owned();
            for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                if let Ok(m) = f.metadata() {
                    out.push((
                        fp.clone(),
                        f.file_name().to_string_lossy().into_owned(),
                        m.len(),
                        m.modified().unwrap_or(std::time::UNIX_EPOCH),
                    ));
                }
            }
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.3));
        out
    }

    /// A crash report's text.
    pub fn crash_report(&self, fingerprint: &str, name: &str) -> io::Result<String> {
        if !safe_name(fingerprint) || !safe_name(name) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad name"));
        }
        std::fs::read_to_string(self.0.dir.join("reports").join(fingerprint).join(name))
    }

    /// Keeps an alert the Site Manager raises itself (N5, idn-site-manager.md §SM.7.2: a machine's
    /// clock or link, a stream's loss), with the machines' own: about the machine
    /// `fingerprint` ("" for the site), from `app`, at `level` (`warning`, `ok`, …).
    pub fn add_alert(
        &self,
        fingerprint: &str,
        app: &str,
        level: &str,
        text: &str,
    ) -> io::Result<()> {
        let at = idn_common::epoch::secs();
        keep_alert(
            &self.0.dir,
            fingerprint,
            &Element::new("idn_node_alert")
                .with_attr("at", &at.to_string())
                .with_attr("app", app)
                .with_attr("level", level)
                .with_text(text),
        )
    }

    /// The machines' alerts (idn-site-manager.md §SM.7.1), newest first (the last 1000): when (Unix
    /// seconds), the machine's fingerprint, the program, the level, the text.
    pub fn alerts(&self) -> Vec<(u64, String, String, String, String)> {
        read_alerts(&self.0.dir)
    }

    /// The alerts with the typed events they carry (§N.41), newest first (the last 1000).
    pub fn alert_entries(&self) -> Vec<AlertEntry> {
        read_alert_entries(&self.0.dir)
    }

    /// Keeps a typed event the Site Manager raises itself (§N.41: a version mismatch, a
    /// join denied), with the machines' own: as [`add_alert`](Self::add_alert), carrying
    /// the event's name and fields.
    pub fn add_event(
        &self,
        fingerprint: &str,
        app: &str,
        level: &str,
        event: &str,
        text: &str,
        detail: &serde_json::Value,
    ) -> io::Result<()> {
        let at = idn_common::epoch::secs();
        keep_alert(
            &self.0.dir,
            fingerprint,
            &Element::new("idn_node_alert")
                .with_attr("at", &at.to_string())
                .with_attr("app", app)
                .with_attr("level", level)
                .with_attr("event", event)
                .with_attr("detail", &detail.to_string())
                .with_text(text),
        )
    }

    /// The IDN Node `fingerprint`'s transmitters' levels for the matrix's meters
    /// (idn-routing.md §A.15): `<levels><tx name db/>…</levels>`. Asking counts as
    /// watching: its programs report while asked.
    pub fn node_levels(&self, fingerprint: &str, timeout: Duration) -> io::Result<Element> {
        let r = self.node_set(
            fingerprint,
            Element::new("idn_node_set").with_child(Element::new("levels")),
            timeout,
        )?;
        Ok(r.child("levels")
            .cloned()
            .unwrap_or_else(|| Element::new("levels")))
    }

    /// Asks the IDN Node `fingerprint` for its logs (idn-node.md §N.16) and keeps them as a
    /// snapshot (the newest 20 per device): its name (`YYYYMMDD-HHMMSS`).
    pub fn collect_logs(&self, fingerprint: &str, timeout: Duration) -> io::Result<String> {
        let r = self.command_node(
            fingerprint,
            &idn_open_protocol::node::command::Command::Logs,
            timeout,
        )?;
        // Refused by the machine: the caller's request (InvalidInput, a 400 on the APIs),
        // not this side's failure.
        if r.attr("ok") != Some("true") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                r.attr("error").unwrap_or("the Node refused").to_owned(),
            ));
        }
        let t = idn_open_protocol::localtime::now();
        let stamp = format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        );
        let dev = self.0.dir.join("node-logs").join(fingerprint);
        let dir = dev.join(&stamp);
        std::fs::create_dir_all(&dir)?;
        for (k, l) in r.children_named("log").enumerate() {
            let app: String = l
                .attr("app")
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            let head = format!(
                "# {} on {}{}\n",
                l.attr("path").unwrap_or(""),
                fingerprint,
                match (l.attr("error"), l.attr("cut")) {
                    (Some(e), _) => format!(" — not read: {e}"),
                    (None, Some("true")) => " — its newest part".to_owned(),
                    _ => String::new(),
                }
            );
            std::fs::write(
                dir.join(format!(
                    "{:02}-{}.log",
                    k + 1,
                    if app.is_empty() { "log" } else { &app }
                )),
                head + &l.text,
            )?;
        }
        // The newest 20 snapshots.
        let mut all: Vec<_> = std::fs::read_dir(&dev)?
            .flatten()
            .map(|e| e.path())
            .collect();
        all.sort();
        let extra = all.len().saturating_sub(20);
        for p in all.into_iter().take(extra) {
            let _ = std::fs::remove_dir_all(p);
        }
        Ok(stamp)
    }

    /// The log snapshots kept: (device, snapshot, its files with their sizes), newest first.
    pub fn log_snapshots(&self) -> Vec<LogSnapshot> {
        let mut out = Vec::new();
        for d in std::fs::read_dir(self.0.dir.join("node-logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let fp = d.file_name().to_string_lossy().into_owned();
            for s in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let mut files: Vec<(String, u64)> = std::fs::read_dir(s.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|f| {
                        (
                            f.file_name().to_string_lossy().into_owned(),
                            f.metadata().map_or(0, |m| m.len()),
                        )
                    })
                    .collect();
                files.sort();
                out.push((
                    fp.clone(),
                    s.file_name().to_string_lossy().into_owned(),
                    files,
                ));
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1));
        out
    }

    /// One file of a log snapshot.
    pub fn log_file(&self, fingerprint: &str, snapshot: &str, file: &str) -> io::Result<String> {
        if ![fingerprint, snapshot, file].iter().all(|n| safe_name(n)) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad name"));
        }
        std::fs::read_to_string(
            self.0
                .dir
                .join("node-logs")
                .join(fingerprint)
                .join(snapshot)
                .join(file),
        )
    }
}

/// `<idn_site_transmitters>` (§E.12.12): each machine's reported audio transmitters, with
/// their channel counts, labels and origins (§A.16, `origin_kind`, `origin_device`,
/// `origin_channels`, where the program said); at most 1024.
pub(super) fn site_transmitters(reports: &[super::NodeReport]) -> Element {
    // Well under a trust message's limit (1 MiB): one machine's long labels made the reply
    // too long for every machine asking, ending their trust sessions.
    const MAX_REPLY: usize = 512 * 1024;
    const MAX_LABELS: usize = 8 * 1024;
    let cut = |v: &str, n: usize| -> String {
        let mut end = v.len().min(n);
        while !v.is_char_boundary(end) {
            end -= 1;
        }
        v[..end].to_owned()
    };
    let mut out = Element::new("idn_site_transmitters");
    let mut size = 0usize;
    for r in reports {
        let name = idn_open_protocol::node::report::Head::read(&r.report).map(|h| h.name);
        let machine = cut(name.as_deref().unwrap_or(""), 256);
        for t in r.report.children_named("audio_tx").take(1024) {
            if out.children.len() >= 1024 || size >= MAX_REPLY {
                return out;
            }
            let mut tx = Element::new("tx")
                .with_attr("name", &cut(t.attr("name").unwrap_or(""), 256))
                .with_attr("channels", &cut(t.attr("channels").unwrap_or("2"), 8))
                .with_attr("labels", &cut(t.attr("labels").unwrap_or(""), MAX_LABELS))
                .with_attr("machine", &machine);
            if let Some(o) = idn_open_protocol::node::routing::AudioOrigin::from_element(t) {
                for (k, v) in o.attrs() {
                    tx = tx.with_attr(k, &cut(&v, 256));
                }
            }
            size += tx.to_xml().len();
            out = out.with_child(tx);
        }
    }
    out
}

#[cfg(test)]
mod site_tx_tests {
    use idn_open_protocol::xml::Element;

    #[test]
    fn the_sites_transmitters_with_their_channels() {
        let report = |machine: &str, txs: &[(&str, &str)]| crate::NodeReport {
            fingerprint: machine.into(),
            report: txs.iter().fold(
                Element::new(idn_open_protocol::node::report::ELEMENT).with_attr("name", machine),
                |e, (n, ch)| {
                    e.with_child(
                        Element::new("audio_tx")
                            .with_attr("name", n)
                            .with_attr("channels", ch),
                    )
                },
            ),
            age: std::time::Duration::ZERO,
            address: None,
        };
        let l = super::site_transmitters(&[
            report("BOOTH", &[("BOOTH (Desk)", "64"), ("BOOTH (Mic)", "1")]),
            report("STAGE", &[("STAGE (Stagebox)", "32")]),
        ]);
        let got: Vec<(String, String, String)> = l
            .children_named("tx")
            .map(|t| {
                (
                    t.attr("name").unwrap().to_owned(),
                    t.attr("channels").unwrap().to_owned(),
                    t.attr("machine").unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[2],
            ("STAGE (Stagebox)".into(), "32".into(), "STAGE".into())
        );
        // A transmitter's origin (§A.16), where its program said it, goes with it.
        let mut with_origin = report("FOH", &[("FOH (Stage box)", "2")]);
        with_origin.report.children[0] = with_origin.report.children[0]
            .clone()
            .with_attr("origin_kind", "network_device")
            .with_attr(
                "origin_channels",
                "Stage Box Left/Mic 5,Stage Box Left/Mic 6",
            );
        let l = super::site_transmitters(&[with_origin]);
        let o =
            idn_open_protocol::node::routing::AudioOrigin::from_element(&l.children[0]).unwrap();
        assert_eq!(o.kind, "network_device");
        assert_eq!(o.channels[1], "Stage Box Left/Mic 6");
        assert!(idn_open_protocol::node::routing::AudioOrigin::from_element(&got_none()).is_none());
        fn got_none() -> idn_open_protocol::xml::Element {
            idn_open_protocol::xml::Element::new("tx").with_attr("name", "X")
        }
    }
}
