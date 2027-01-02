//! An output's start and end: its name checked, its sender, announcements and worker
//! started, and its withdrawal when dropped.

use super::*;

/// Refuses names that can't be published as given.
pub(super) fn check_name(name: &str, full_name: &str) -> io::Result<()> {
    let bad = |m: String| Err(io::Error::new(io::ErrorKind::InvalidInput, m));
    if name.trim().is_empty() {
        return bad("the output name is empty".into());
    }
    if name.chars().any(char::is_control) {
        return bad(format!(
            "the output name {name:?} contains control characters"
        ));
    }
    if full_name.len() > MAX_FULL_NAME {
        return bad(format!(
            "the output name is too long: \"{full_name}\" is {} bytes, at most {MAX_FULL_NAME} \
             (here the name itself may have {})",
            full_name.len(),
            MAX_FULL_NAME.saturating_sub(full_name.len() - name.len())
        ));
    }
    Ok(())
}

impl Output {
    /// Starts the output and announces it. Fails if the port is taken, the Discovery
    /// Server can't be reached, or the name can't be published: empty, with control
    /// characters, or a full name over [`MAX_FULL_NAME`] bytes.
    pub fn new(publisher: &Publisher, cfg: OutputConfig) -> io::Result<Self> {
        Self::start(publisher, cfg, None)
    }

    /// [`Output::new`], or a routing source when `route` is given ([`Router`]).
    pub(super) fn start(
        publisher: &Publisher,
        mut cfg: OutputConfig,
        route: Option<Arc<crate::sender::Route>>,
    ) -> io::Result<Self> {
        let routing = route.is_some();
        // A rate with a zero part becomes 60000/1001, as NDI 6.3 senders do (§2.4).
        if cfg.frame_rate.0 == 0 || cfg.frame_rate.1 == 0 {
            cfg.frame_rate = (60000, 1001);
        }
        let full_name = publisher.full_name(&cfg.name);
        check_name(&cfg.name, &full_name)?;
        let on = if publisher.0.local_only {
            std::net::Ipv4Addr::LOCALHOST
        } else {
            std::net::Ipv4Addr::UNSPECIFIED
        };
        // The multicast stream goes out on one network: the one the media is on.
        let host = &publisher.0.host;
        let mut mc = cfg.multicast.clone().unwrap_or_default();
        if cfg.multicast.is_some() {
            mc.interface = mc.outgoing((!host.all_interfaces).then_some(host.addr));
        }
        let sender = Arc::new(Sender::start_on(
            on,
            cfg.port,
            SenderConfig {
                name: full_name.clone(),
                quality: cfg.quality,
                capabilities: if cfg.remote_control {
                    vec![(
                        crate::remote::CAPABILITY.0.into(),
                        crate::remote::CAPABILITY.1.into(),
                    )]
                } else {
                    Vec::new()
                },
                multicast: cfg.multicast.is_some(),
                hx: false,
                target_mbps: cfg.target_mbps,
                color: cfg
                    .color_info
                    .clone()
                    .unwrap_or_else(|| crate::ext::ColorInfo::from_config(&cfg.color)),
                secure: publisher.0.secure.clone(),
                link: publisher.0.link.clone(),
                frame_streams: cfg.frame_streams,
                adapt_floor: cfg.adapt.then_some(cfg.quality_floor),
                loss_pct: cfg.loss_pct,
                regions: cfg.regions,
                mc,
                codec: cfg.codec.clone(),
                route,
                identify: cfg.identify,
                networks: cfg
                    .networks
                    .clone()
                    .or_else(crate::roads::Networks::of_machine)
                    .unwrap_or_default(),
            },
        )?);
        let shared = Arc::new(Shared {
            captions: Mutex::new(None),
            sent_planes: Mutex::new(None),
            said_large: AtomicBool::new(false),
            rested: AtomicU64::new(0),
            slot: Mutex::new(None),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            submitted: AtomicU64::new(0),
            replaced: AtomicU64::new(0),
            repeated: AtomicU64::new(0),
            size: Mutex::new((0, 0)),
            layout: Mutex::new(None),
            picture_timecode: Mutex::new(None),
            audio_timecode: Mutex::new(None),
            clock: OutputClock::new(),
            format: Mutex::new(LiveFormat {
                alpha: cfg.alpha,
                frame_rate: cfg.frame_rate,
                interlaced: false,
            }),
        });
        // Inputs of this process may take its frames as they are (local.rs); a routing
        // source has none.
        if !routing {
            crate::local::register(&sender);
        }
        // From here on a failure drops `out`, which undoes everything.
        let mut out = Output {
            shared: shared.clone(),
            worker: None,
            first: Identity::new(publisher, full_name.clone(), &sender),
            later: std::sync::OnceLock::new(),
            sender: sender.clone(),
            routing,
            presence: Mutex::new(None),
            changing: Mutex::new(()),
            node_channels: std::sync::atomic::AtomicU32::new(0),
            audio_labels: Mutex::new(cfg.audio_labels.clone()),
            color: Mutex::new(
                cfg.color_info
                    .clone()
                    .unwrap_or_else(|| crate::ext::ColorInfo::from_config(&cfg.color)),
            ),
            cfg: cfg.clone(),
        };
        let mut presence = out.presence_on(publisher, &full_name, cfg.listed)?;
        if cfg.listed {
            presence.list();
        }
        *out.presence.lock_ok() = Some(presence);
        out.worker = Some(
            std::thread::Builder::new()
                .name(format!("output {}", cfg.name))
                .spawn(move || worker(shared, sender, cfg))?,
        );
        Ok(out)
    }

    /// Who it is now.
    pub(super) fn identity(&self) -> &Identity {
        self.later.get().unwrap_or(&self.first)
    }

    /// The extension list as discovery shows it (§E.2.2) on `p`, with the link only while
    /// it is listening (§E.11.2).
    fn extensions(&self, p: &PublisherInner) -> String {
        let l = crate::ext::announced_with(
            p.secure
                .as_ref()
                .is_some_and(|s| s.passphrase_key().is_some()),
            p.secure.as_ref().is_some_and(|s| s.site.is_some()),
        );
        let l = if self.cfg.identify {
            format!("{l} {}", crate::ext::IDENTIFY)
        } else {
            l
        };
        if self.sender.link_on() {
            format!("{l} {}", crate::link::TOKEN)
        } else {
            l
        }
    }

    /// How it is announced on `publisher` as `full_name`, not announced yet
    /// ([`Presence::list`]); with `monitored`, its live status on the Discovery Server.
    fn presence_on(
        &self,
        publisher: &Publisher,
        full_name: &str,
        monitored: bool,
    ) -> io::Result<Presence> {
        let (p, cfg, sender) = (&publisher.0, &self.cfg, &self.sender);
        let ext_list = self.extensions(p);
        // Roles go to discovery with the list, not to connections (§E.2.2). A screen that
        // takes control says so, with its machine's key and its site (§E.25: IDN Remote
        // lists such screens, linked or of its site, without connecting).
        let site = p.secure.as_ref().and_then(|s| s.site.as_ref());
        let control: Vec<String> = if cfg.remote_control {
            std::iter::once("control/1".to_owned())
                .chain(
                    site.map(|e| format!("idnfp/{}", crate::trust::pair::short(&e.fingerprint()))),
                )
                .chain(site.and_then(|e| e.ca_id()).map(|ca| format!("idnca/{ca}")))
                .collect()
        } else {
            Vec::new()
        };
        let announced = std::iter::once(ext_list.clone())
            .chain(
                cfg.roles
                    .iter()
                    .filter(|r| !r.is_empty() && !r.contains(char::is_whitespace))
                    .cloned(),
            )
            .chain(control)
            .chain([crate::ext::run_token()])
            .collect::<Vec<_>>()
            .join(" ");
        let mut presence = Presence {
            publisher: publisher.clone(),
            published: Published {
                name: full_name.to_owned(),
                port: sender.port(),
                groups: p.groups.clone(),
                routing: self.routing,
                idn_ext: Some(announced),
            },
            listed: None,
            advertiser: None,
            status: Vec::new(),
        };
        // (An output started unlisted has no monitoring advertisement.)
        if p.monitoring && monitored && !matches!(p.server, ListServer::None) {
            let a = crate::discovery::ds::Advertiser::source(
                p.server.clone(),
                full_name,
                sender.port(),
                &p.groups,
                crate::discovery::ds::IDN_SOURCE_PROPERTIES,
            );
            let ci = self.color_info();
            for (k, v) in [
                ("sdk-version", crate::control::SDK_VERSION.to_owned()),
                ("source-name", full_name.to_owned()),
                ("source-url", format!("{}:{}", p.host.addr, sender.port())),
                ("video-present", "true".into()),
                (
                    "video-codec",
                    if cfg.alpha { "shq7" } else { "shq2" }.into(),
                ),
                (
                    "video-frame-rate",
                    format!("{}/{}", cfg.frame_rate.0, cfg.frame_rate.1),
                ),
                ("video-frame-type", "progressive".into()),
                ("video-has-alpha", cfg.alpha.to_string()),
                ("video-color-primaries", ci.primaries.clone()),
                ("video-transfer-function", ci.transfer.clone()),
                ("video-matrix-coefficients", ci.matrix.clone()),
                ("x-idn-extensions", ext_list),
            ] {
                a.set(k, v);
            }
            let props = a.props.clone();
            presence.advertiser = Some(a);
            let (shared, sender) = (self.shared.clone(), sender.clone());
            presence.status.push(
                std::thread::Builder::new()
                    .name(format!("status {}", cfg.name))
                    .spawn(move || report_status(&shared, &sender, &props))?,
            );
        }
        Ok(presence)
    }

    /// An output that refused every receiver so far, its publisher made with
    /// [`SecureConfig::refusing`](crate::secure::SecureConfig::refusing), goes on with the
    /// encryption, the machine's name and the announcements of `publisher`, made once its
    /// encryption was there. Nothing that runs is interrupted: its port, its taps and its
    /// pictures and sound stay as they are, and receivers are let in from now on.
    /// Its [`name`](Output::name) may change (the IDN Node's name for the machine), and what
    /// [`set_audio_origin`](Output::set_audio_origin) was told before is to be told again.
    ///
    /// So does one that is on this machine's own address only
    /// ([`PublisherConfig::local_only`](super::PublisherConfig::local_only)) and has no
    /// encryption: receivers that are connected go on unencrypted, those that connect from
    /// now on are encrypted. It stays on that address.
    ///
    /// Any other output (one that did this already too) stays as it is. Fails,
    /// with the output as it was, for a `publisher` without encryption or that refuses too,
    /// a name that can't be published, or a thread that can't be started.
    pub fn take_site(&self, publisher: &Publisher) -> io::Result<()> {
        let _one = self.changing.lock_ok();
        let waits = self.presence.lock_ok().as_ref().is_some_and(|p| {
            let p = &p.publisher.0;
            match &p.secure {
                Some(s) => s.is_refusing(),
                None => p.local_only,
            }
        });
        if !waits {
            return Ok(());
        }
        let secure = publisher.0.secure.clone().filter(|s| !s.is_refusing());
        let Some(secure) = secure else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the publisher has no encryption to give the output",
            ));
        };
        let full_name = publisher.full_name(&self.cfg.name);
        check_name(&self.cfg.name, &full_name)?;
        let listed = self.listed();
        let mut new = self.presence_on(publisher, &full_name, listed)?;
        // Let in before it is announced: who finds it may connect at once.
        self.sender.set_site(full_name.clone(), secure);
        let _ = self
            .later
            .set(Identity::new(publisher, full_name, &self.sender));
        // (Said as announced meanwhile: a program keeps what it reads there.)
        new.listed = listed.then_some(None);
        let old = self.presence.lock_ok().replace(new);
        // Withdrawn first, without the lock: a goodbye for the same name must not follow
        // its announcement.
        let mut threads = Vec::new();
        if let Some(mut old) = old {
            old.unlist();
            threads.append(&mut old.status);
        }
        if let Some(new) = self.presence.lock_ok().as_mut() {
            new.status.append(&mut threads);
            if listed {
                new.list();
            }
        }
        Ok(())
    }
}

impl Identity {
    fn new(publisher: &Publisher, full_name: String, sender: &Sender) -> Identity {
        let p = &publisher.0;
        let node = p
            .secure
            .as_ref()
            .filter(|_| !p.unlisted)
            .and_then(|s| s.site.as_ref())
            .and_then(|e| e.node_register("output", &full_name, Some(sender.port())));
        Identity {
            meter: node.as_ref().map(|r| r.meter()),
            full_name,
            node,
        }
    }
}

impl Presence {
    /// Announces it (mDNS or the listing, and the Discovery Server): its registration is
    /// kept across server restarts (a server that is down is retried).
    fn list(&mut self) {
        let p = &self.publisher.0;
        p.announced.add(&self.published);
        self.listed = Some((!matches!(p.server, ListServer::None)).then(|| {
            crate::discovery::ds::SourceRegistration::start(p.server.clone(), &self.published)
        }));
    }

    /// Takes it out of mDNS or the listing, and of the Discovery Server (its registration,
    /// dropped, leaves it), if it is announced.
    fn unlist(&mut self) {
        if self.listed.take().is_none() {
            return;
        }
        self.publisher.0.announced.remove(&self.published);
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        crate::local::unregister(self.sender.port());
        // Each step that takes over a second is logged: a host's exit that waits on an
        // output can then say which.
        let name = self.name().to_owned();
        let timed = |what: &str, f: &mut dyn FnMut()| {
            let t = Instant::now();
            f();
            if t.elapsed() >= std::time::Duration::from_secs(1) {
                crate::log::log(&format!(
                    "output {name}: closing: {what} took {:.1} s",
                    t.elapsed().as_secs_f64()
                ));
            }
        };
        // A plain drop is a shutdown (no-op if `close` already announced a departure).
        timed("telling the receivers", &mut || {
            self.sender.depart(crate::ext::Departure::Shutdown)
        });
        // Set the flag under the slot lock: the worker checks it under that lock before
        // waiting, so the wake-up can't fall between its check and its wait.
        {
            let _slot = self.shared.slot.lock_ok();
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        self.shared.ready.notify_all();
        let mut worker = self.worker.take();
        timed("its worker", &mut || {
            if let Some(w) = worker.take() {
                let _ = w.join();
            }
        });
        let Some(mut presence) = self.presence.lock_ok().take() else {
            return;
        };
        timed("its status thread", &mut || {
            for t in presence.status.drain(..) {
                let _ = t.join();
            }
        });
        timed("its monitoring advertisement", &mut || {
            drop(presence.advertiser.take())
        });
        timed("its announcement", &mut || presence.unlist());
    }
}

impl Output {
    /// Announces it (`true`) or takes it out of source lists (`false`); it keeps running
    /// either way, receivers already connected included. See [`OutputConfig::listed`].
    pub fn set_listed(&self, on: bool) {
        let _one = self.changing.lock_ok();
        if let Some(p) = self.presence.lock_ok().as_mut() {
            match (on, p.listed.is_some()) {
                (true, false) => p.list(),
                (false, true) => p.unlist(),
                _ => {}
            }
        }
    }

    /// Whether it is announced ([`Output::set_listed`]).
    pub fn listed(&self) -> bool {
        let p = self.presence.lock_ok();
        p.as_ref().is_some_and(|p| p.listed.is_some())
    }
}
