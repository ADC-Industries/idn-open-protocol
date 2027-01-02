//! The source's control messages, as an input reads them.

use super::*;

impl Worker {
    pub(super) fn on_text(&mut self, f: &Frame, from_conn: Option<u32>) {
        if from_conn.is_some_and(|c| self.session.roads.is_second(c)) {
            return self.on_second_text(f);
        }
        self.stat(|s| s.metadata += 1);
        let xml = match f.text_payload() {
            Ok(x) => x.to_owned(),
            Err(e) => {
                return self.emit(InputEvent::Error(format!(
                    "kind {}: bad text payload ({e})",
                    f.kind
                )));
            }
        };
        if let Some(mut e) = parse_element(&xml) {
            // The test switch's plain NDI receiver doesn't see the sender's IDN extensions.
            if self.cfg.secure.is_none() && crate::ext::test_plain_ndi() {
                e.attrs.remove("x_idn_ext");
            }
            let from_active = from_conn.is_none_or(|c| c == self.active);
            if !self.same_source_named(&e, from_active) {
                return;
            }
            match e.name.as_str() {
                // The source refused this receiver (§E.10.7) and says why.
                // The source is on this machine and offers its ring (§E.26): taken when it
                // can be opened here (the same account, or another account when both are
                // in the trusted group: `idn_common::shm`), else the connection carries on
                // as it is.
                "x_idn_machine" if from_active && !self.cfg.machine => {
                    self.send_active(kind::CONTROL, &machine_no(&e));
                }
                // Where the source's pictures or sound left the connection for the rings:
                // from these on, through the rings (those the watcher passed on already,
                // still there, taken now).
                "x_idn_machine_from" if from_active && self.session.rings_named(&e).is_some() => {
                    self.on_machine_from(&e);
                    return;
                }
                // The same rings again (a repeated offer): taken already.
                "x_idn_machine"
                    if from_active
                        && self
                            .session
                            .rings_named(&e)
                            .is_some_and(|m| Some(m.control.as_str()) == e.attr("control")) =>
                {
                    self.on_machine_again(&e);
                }
                "x_idn_machine" if from_active => self.on_machine_offer(&e),
                "x_idn_refused" => {
                    self.emit(InputEvent::Error(format!(
                        "refused by the source: {}",
                        e.attr("reason").unwrap_or("no reason given")
                    )));
                }
                // The key memory (§E.11.4), by the name the source announces.
                "ndi_identify" if from_active && self.session.link_peer_key.is_some() => {
                    self.check_link_key(&e);
                }
                // Group keys, only from the session's own link (§E.17.2).
                "x_idn_mc_key" if from_active && self.session.link.is_some() => {
                    self.on_mc_key(&e);
                    return;
                }
                "ndi_version" if from_active => self.on_version(&e),
                "x_idn_color" if from_active && self.session.ext.has("color") => {
                    self.session
                        .color
                        .get_or_insert_with(Default::default)
                        .apply_x_idn_color(&e);
                    return;
                }
                "x_idn_bye" if from_active && self.session.ext.has("resume") => {
                    let d = crate::ext::parse_bye(&e);
                    self.log(format!("source is leaving: {d:?}"));
                    self.session.bye = Some(d);
                    return;
                }
                "x_idn_sender_stats" if from_active && self.session.ext.has("stats") => {
                    let r = crate::ext::SenderReport::parse(&e);
                    self.group_sent(r.v_tx, r.group_a_tx);
                    self.stat(|s| s.sender_report = Some(r));
                    return;
                }
                "x_idn_pong" if from_active && self.session.ext.has("stats") => {
                    self.on_pong(&e);
                    return;
                }
                // The sync group's delay, as the sender announces it (§E.14.4).
                "x_idn_sync" if from_active => {
                    self.on_sync(&e);
                    return;
                }
                "x_idn_ping" if from_active && self.session.ext.has("stats") => {
                    let m = crate::ext::pong_for(&e);
                    self.send_active(kind::CONTROL, &m);
                    return;
                }
                // The source asks this input to identify itself (§E.29): kept for the
                // application, the latest one; logged at most once a second.
                "x_idn_identify" if from_active && self.session.ext.has("identify") => {
                    self.on_identify_request(&e);
                    return;
                }
                // The source sends over two networks, and says where it can be reached.
                crate::roads::OFFER if from_active => {
                    self.on_roads_offer(&e);
                    return;
                }
                // Extension messages are never shown as metadata.
                n if n.starts_with("x_idn_") => return,
                _ => {}
            }
        }
        if let Some(e) = parse_element(&xml).filter(|e| e.name == "ndi_routing") {
            self.on_routing(&e, from_conn);
        }
        // Only the session's own source may move it to multicast: not a routing source or
        // a connection already replaced.
        if xml.starts_with("<ndi_multicast_v2")
            && self.cfg.transports.contains(&Transport::Multicast)
            && from_conn.is_none_or(|c| c == self.active)
        {
            self.join_multicast(&xml);
        }
        self.text_told(&xml);
        self.emit(InputEvent::Metadata { kind: f.kind, xml });
    }

    /// After a fast reconnect to the last address: the same source, or looked up
    /// again by name. False when it is another source and the session ended.
    fn same_source_named(&mut self, e: &control::Element, from_active: bool) -> bool {
        if e.name == "ndi_identify"
            && from_active
            && let Some(n) = e.attr("name")
        {
            let expected = self
                .finding
                .expect_name
                .take()
                .filter(|x| !x.name.is_empty() && (x.must || Instant::now() < x.until));
            if let Some(x) = expected
                && x.name != n
            {
                self.log(format!(
                    "the last address is now \"{n}\", not \"{}\": looking the source up again",
                    x.name
                ));
                self.leave_last_address(format!("another source (\"{n}\") at the last address"));
                return false;
            }
            self.finding.peer_name = Some(n.to_owned());
            // (A routed target's address is not the one the name was found at.)
            if let Some((list, addr)) = &self.finding.listed
                && self.finding.last_addr == Some(*addr)
                && !n.is_empty()
            {
                let at = known::Reached {
                    addr: *addr,
                    announced: n.to_owned(),
                    link: self.linking.hint,
                };
                known::remember(list, &self.cfg.source, at);
            }
        }
        true
    }

    /// Ends the session with whatever is at the source's last address: it isn't the source
    /// (`why`), which is looked up again and not tried there any more.
    pub(super) fn leave_last_address(&mut self, why: String) {
        if let Some((list, _)) = self.finding.listed.take() {
            known::forget(&list, &self.cfg.source);
        }
        self.finding.expect_name = None;
        self.finding.last_addr = None;
        self.finding.fast_until = None;
        self.finding.peer_name = None;
        self.end_session();
        self.pending_lost = Some(why);
    }

    /// `x_idn_machine_from`: where the source's pictures or sound left the connection for
    /// the rings. Its sound waits for the last block the source sent over the connection
    /// (`sound_after`, its timecode), where that isn't in yet. The pictures come from one
    /// set of rings at a time (the full picture's, a smaller size's): the others' go
    /// unread from here on. `pic="off"`: from none, over the connection.
    pub(super) fn on_machine_from(&mut self, e: &control::Element) {
        let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u64>().ok());
        let last = self.session.source.last_audio.as_ref().map(|a| a.timecode);
        let Some(epoch) = self.session.rings_named(e).map(|m| m.epoch) else {
            return;
        };
        if e.attr("pic") == Some("off") {
            if let Some(m) = self.session.rings_mut(epoch) {
                m.from.0 = None;
            }
            self.session.small.clear();
            return;
        }
        if num("pic").is_some() {
            self.session.small.retain(|m| m.epoch == epoch);
            if let Some(m) = self.session.machine.as_mut().filter(|m| m.epoch != epoch) {
                m.from.0 = None;
            }
        }
        let Some(m) = self.session.rings_mut(epoch) else {
            return;
        };
        let seen = m.seen;
        let mut again = Vec::new();
        let mut sound_gone = 0;
        if let (Some(p), None) = (num("pic"), m.from.0) {
            m.from.0 = Some(p);
            let oldest = seen.0.saturating_sub(crate::machine::PIC_SLOTS as u64 - 1);
            again.extend((p.max(oldest)..=seen.0).map(|q| (false, q)));
        }
        if let (Some(a), None) = (num("sound"), m.from.1) {
            m.from.1 = Some(a);
            m.held = e
                .attr("sound_after")
                .and_then(|t| t.parse::<i64>().ok())
                .filter(|&t| last != Some(t))
                .map(|after| HeldSound {
                    after,
                    until: Instant::now() + RING_SOUND_WAIT,
                    blocks: Vec::new(),
                });
            let slots = m.sound_slots() as u64;
            let oldest = (seen.1 + 1).saturating_sub(slots);
            sound_gone = oldest.saturating_sub(a.max(1)) as usize;
            again.extend((a.max(oldest)..=seen.1).map(|q| (true, q)));
        }
        self.count_sound_gone(sound_gone);
        for (sound, q) in again {
            self.machine_item(epoch, sound, q);
        }
    }

    /// `x_idn_machine` for the rings taken already: answered as before.
    fn on_machine_again(&mut self, e: &control::Element) {
        #[cfg(feature = "gpu")]
        let gpu = self.session.rings_named(e).is_some_and(|m| m.gpu.is_some());
        #[cfg(not(feature = "gpu"))]
        let gpu = false;
        let ok = format!(
            r#"<x_idn_machine_ok gen="{}"{}{}/>"#,
            e.attr("gen").unwrap_or(""),
            crate::machine::gpu_answer(e, gpu, self.cfg.wants_precise()),
            small_mark(e)
        );
        self.send_active(kind::CONTROL, &ok);
    }

    /// `x_idn_machine`, a new offer of the source's rings: opened and watched, or refused
    /// when they can't be opened here or nothing can watch them. Those of the smaller picture
    /// asked for (`size`) are taken beside the others, and answered as such.
    fn on_machine_offer(&mut self, e: &control::Element) {
        let small = e.attr("size");
        let generation = e.attr("gen").unwrap_or("").to_owned();
        let num = |k: &str| e.attr(k).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        // Where the names are (Windows: the global namespace or the source's
        // session's).
        let ns = e.attr("ns").and_then(idn_common::shm::Namespace::parse);
        let ring = |name: Option<&str>, bytes: usize, slots: usize| {
            name.map(|n| crate::machine::Ring::open(n, bytes, slots, ns))
                .transpose()
        };
        let opened =
            crate::machine::Control::open(e.attr("control").unwrap_or(""), ns).and_then(|c| {
                let pic = ring(e.attr("ring"), num("slot_bytes"), crate::machine::PIC_SLOTS)?;
                let (bytes, slots) = (num("audio_slot_bytes"), num("audio_slots"));
                let sound = ring(e.attr("audio_ring"), bytes, slots)?;
                Ok((c, pic, sound))
            });
        // (Without their watcher nobody would read what leaves the connection for them.)
        let epoch = self.machine_epoch + 1;
        let watched = opened.and_then(|(control, pic, sound)| {
            let (name, seen) = (control.name().to_owned(), control.heads());
            let (inbox, sound_only) = (self.tx.clone(), !self.cfg.receive_video);
            // (As opened: what the offer says of a ring it doesn't name is not looked at.)
            let slots = super::rings::sound_ring_slots(sound.as_ref());
            let stop = start_watching(control, inbox, epoch, seen, slots, sound_only)?;
            Ok((name, pic, sound, seen, stop))
        });
        match watched {
            Ok((control, pic, sound, seen, stop)) => {
                self.machine_epoch = epoch;
                // The GPU ring too, where both are on this GPU (§E.27).
                #[cfg(feature = "gpu")]
                let gpu = self.open_gpu_ring(e, &control);
                #[cfg(feature = "gpu")]
                let gpu_ok = gpu.is_some();
                #[cfg(not(feature = "gpu"))]
                let gpu_ok = false;
                self.log(format!(
                    "<- media: through shared memory on this machine ({control}{}{}{})",
                    small.map_or(String::new(), |s| format!(", at {s}")),
                    pic.as_ref()
                        .map_or(String::new(), |r| format!(", pictures {}", r.name())),
                    sound
                        .as_ref()
                        .map_or(String::new(), |r| format!(", sound {}", r.name()))
                ));
                let rings = MachineIn {
                    control,
                    generation: generation.clone(),
                    epoch,
                    #[cfg(feature = "gpu")]
                    host: None,
                    pic,
                    sound,
                    from: (None, None),
                    seen,
                    held: None,
                    behind: false,
                    copying: None,
                    stop,
                    #[cfg(feature = "gpu")]
                    gpu,
                };
                if small.is_some() {
                    // (Those the pictures come from now go on until these take over.)
                    self.session.small.retain(|m| m.from.0.is_some());
                    self.session.small.push(rings);
                } else {
                    // (The rings before these, if any, and their watcher go; what is held of
                    // their sound is handed over first.)
                    self.release_ring_sound(true);
                    self.session.machine = Some(rings);
                }
                let gpu = crate::machine::gpu_answer(e, gpu_ok, self.cfg.wants_precise());
                self.send_active(
                    kind::CONTROL,
                    &format!(
                        r#"<x_idn_machine_ok gen="{generation}"{gpu}{}/>"#,
                        small_mark(e)
                    ),
                );
            }
            Err(err) => {
                if small.is_none() {
                    self.session.machine = None;
                }
                self.log(format!(
                    "<- media: the source's shared memory: {err}; over the connection"
                ));
                self.send_active(kind::CONTROL, &machine_no(e));
            }
        }
    }

    /// `ndi_identify` on a link: the source's link key checked against the key memory
    /// (§E.11.4), by the name the source announces.
    fn check_link_key(&mut self, e: &control::Element) {
        let (name, fp) = (
            e.attr("name").unwrap_or("").to_owned(),
            self.session.link_peer_key.take().unwrap_or_default(),
        );
        let changed = self
            .linking
            .cfg
            .as_ref()
            .is_some_and(|lc| lc.keys.check(&name, &fp));
        if changed {
            self.emit(InputEvent::Error(format!(
                "the link key of \"{name}\" changed since the last connection (reinstalled, or another device using its name?); connecting anyway"
            )));
            self.stat(|s| s.key_changed = true);
        }
    }

    /// `x_idn_mc_key`: a group key for encrypted multicast (§E.17.2).
    fn on_mc_key(&mut self, e: &control::Element) {
        let rejected = self.queue.mc_rejected.clone();
        let keys = self
            .session
            .mc_keys
            .get_or_insert_with(|| crate::mcast::Keyring::new(rejected));
        if !keys.add(e) {
            self.log("malformed x_idn_mc_key; ignored".to_owned());
        }
    }

    /// The source's `ndi_version`: a new session, its extensions agreed, requests changed
    /// while it started sent again, and a resume after a reconnect (§E.4).
    fn on_version(&mut self, e: &control::Element) {
        // A new session: keys and message order of the last one are no use.
        self.session.mc_keys = None;
        self.session.mc_seq = Default::default();
        if e.attr("x_idn_ext").is_some_and(crate::link::offered) {
            self.try_upgrade();
        }
        if let Some(s) = &mut self.sync {
            s.set_peer(crate::ext::lists(e, crate::sync::TOKEN));
        }
        self.session.ext =
            crate::ext::Active::negotiate_with(e.attr("x_idn_ext"), self.cfg.identify);
        self.queue.identify.lock_ok().supported = self.session.ext.has("identify");
        self.intake
            .source_sends_short(self.session.ext.has("udp-short"));
        self.session.peer_instance = e.attr("x_idn_instance").map(str::to_owned);
        if let Some(i) = &self.session.peer_instance {
            self.finding.met(i);
            // Said over TCP: its port answers there.
            if self.session.link.is_none() {
                self.finding.answers = self.finding.last_addr;
            }
        }
        self.requests_changed_while_starting();
        let names = self.extensions_in_use(e);
        self.stat(|s| s.extensions = names);
        // A reconnect: tell the sender who we were talking to (§E.4).
        if self.session.ext.has("resume")
            && let Some(prev) = self.finding.resume_from.take()
        {
            let m = crate::ext::resume(&prev, self.video.hx_last_counter);
            self.log(format!("-> kind 1: {m}"));
            self.send_active(kind::CONTROL, &m);
        }
    }

    /// The channel list, the size and the picture rate, sent again when they changed
    /// while the session started.
    fn requests_changed_while_starting(&mut self) {
        if self.session.ext.names().is_empty() {
            return;
        }
        // The channel list (§E.21.1).
        if self.cfg.audio_channels != self.session.channels_requested {
            let list = crate::ext::channels_wanted(self.cfg.audio_channels.as_deref());
            self.ask_again(&format!(r#"<x_idn_channels list="{list}"/>"#));
            self.session.channels_requested = self.cfg.audio_channels.clone();
        }
        // The size.
        if self.cfg.max_size != self.session.size_requested {
            let (w, h) = self.cfg.max_size.unwrap_or((0, 0));
            self.ask_again(&format!(r#"<x_idn_size width="{w}" height="{h}"/>"#));
            self.session.size_requested = self.cfg.max_size;
        }
        // The picture rate.
        if self.cfg.picture_every != self.session.every_requested {
            self.ask_again(&super::worker::every_xml(self.cfg.picture_every));
            self.session.every_requested = self.cfg.picture_every;
        }
    }

    /// A request sent to the source on the session's connection.
    fn ask_again(&mut self, xml: &str) {
        self.send_both(kind::CONTROL, xml);
    }

    /// The extensions this session runs with, for the input's stats: those agreed, the
    /// link's, encryption, changed regions and compressed video. Notes whether the source
    /// takes changed regions.
    fn extensions_in_use(&mut self, e: &control::Element) -> Vec<String> {
        let mut names = self.session.ext.names();
        let st = self.queue.stats.lock_ok().clone();
        match st.link_mode {
            // The link, and the authentication it runs with (§E.11.7).
            Some(m) => {
                names.push(crate::link::TOKEN.into());
                // One stream per frame, when both sides have it on (§E.13.1).
                if self.cfg.frame_streams && crate::ext::lists(e, crate::link::FRAMES_TOKEN) {
                    names.push(crate::link::FRAMES_TOKEN.into());
                }
                // Encrypted multicast, when this input takes multicast.
                if self.cfg.transports.contains(&Transport::Multicast)
                    && crate::ext::lists(e, crate::mcast::TOKEN)
                {
                    names.push(crate::mcast::TOKEN.into());
                }
                match m {
                    "s1" => names.push("secure/1".into()),
                    "s2" => names.push("secure/2".into()),
                    _ => {}
                }
                names.sort();
            }
            None if st.encrypted => {
                names.push(
                    if st.site_trust {
                        "secure/2"
                    } else {
                        "secure/1"
                    }
                    .into(),
                );
                names.sort();
            }
            None => {}
        }
        // Changed regions, when both sides have it on (§E.15.1).
        self.session.source.regions_peer = crate::ext::lists(e, crate::regions::TOKEN);
        if self.cfg.regions && self.session.source.regions_peer {
            names.push(crate::regions::TOKEN.into());
            names.sort();
        }
        // Compressed video offered, and this input takes it (§E.18.2).
        if self
            .cfg
            .codec
            .as_ref()
            .is_some_and(|c| c.use_ != crate::codec::CodecUse::Never)
            && crate::ext::lists(e, crate::codec::TOKEN)
        {
            names.push(crate::codec::TOKEN.into());
            names.sort();
        }
        names
    }

    /// `x_idn_pong`: the round trip, and the sender's clock for sync (§E.14.3).
    fn on_pong(&mut self, e: &control::Element) {
        if let Some(t) = e.attr("t").and_then(|t| t.parse::<u64>().ok()) {
            let rtt_us = (self.report.started.elapsed().as_micros() as u64).saturating_sub(t);
            self.stat(|s| s.rtt_ms = Some(rtt_us as f64 / 1000.0));
            let trip_ns = i64::try_from(rtt_us).unwrap_or(i64::MAX);
            self.session.trip = Some(Trip::measured(trip_ns.saturating_mul(1_000)));
            // The sender's clock, for sync (§E.14.3).
            let num = |k: &str| e.attr(k).and_then(|v| v.parse::<i64>().ok());
            if let (Some(s), Some(id), Some(rt)) = (&mut self.sync, num("id"), num("rt")) {
                s.pong(id as u64, rtt_us as i64, rt);
            }
        }
    }

    /// `x_idn_sync`: the sync group's delay, as the sender announces it (§E.14.4).
    fn on_sync(&mut self, e: &control::Element) {
        let delay = e.attr("delay_ms").and_then(|v| v.parse::<f64>().ok());
        if let (Some(s), Some(g), Some(d)) = (&mut self.sync, e.attr("group"), delay) {
            s.announced(g, d);
        }
    }

    /// `x_idn_identify`: the source asks this input to identify itself (§E.29), kept for
    /// the application, the latest one; logged at most once a second.
    fn on_identify_request(&mut self, e: &control::Element) {
        let i = crate::ext::Identify::parse(e);
        if self
            .report
            .identify_logged
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.report.identify_logged = Some(Instant::now());
            self.log(format!(
                "the source asks this input to identify itself ({} s{})",
                i.seconds,
                if i.tone { ", tone" } else { "" }
            ));
        }
        self.queue.identify.lock_ok().asked = Some(i);
    }

    /// `ndi_routing`: a routing source names the source to use (§1.8).
    fn on_routing(&mut self, e: &control::Element, from_conn: Option<u32>) {
        // A routing source names the source to use (§1.8).
        let c = from_conn.unwrap_or(self.active);
        match e.attr("ip").and_then(|a| a.parse::<SocketAddr>().ok()) {
            Some(t) if (c == self.active && self.routing.is_none()) || Some(c) == self.routing => {
                if self.routing.is_none() {
                    self.routing = Some(c);
                    let off = control::EnabledStreams::default().to_xml();
                    if let Some(rs) = self.conns.get_mut(&c) {
                        let _ = send_text(rs, kind::METADATA, &off);
                    }
                } else if let Some(old) = self.conns.remove(&self.active) {
                    let _ = old.shutdown(std::net::Shutdown::Both);
                }
                self.forget_source();
                let name = e.attr("name").unwrap_or("?").to_owned();
                match self.open_session(t) {
                    Ok(()) => {
                        self.router.gone = None;
                        self.router.routed_at = Some(Instant::now());
                        self.emit(InputEvent::State(ConnectionState::Routed { name, addr: t }));
                        // Connected, as to any source: programs that count only that
                        // showed a routed input as down.
                        self.emit(InputEvent::State(ConnectionState::Connected(t)));
                    }
                    Err(e) => {
                        // Retry from the routing source with the normal backoff.
                        self.end_session();
                        self.identify_down();
                        self.pending_lost = Some(format!("routed to {name} at {t}: {e}"));
                    }
                }
            }
            Some(_) => {}
            None => self.log("ndi_routing without a usable ip; ignored"),
        }
    }
}

/// What the answer to the offer `offer` carries when that is of the smaller picture asked
/// for (§E.26): which of the two it answers.
fn small_mark(offer: &control::Element) -> &'static str {
    match offer.attr("size") {
        Some(_) => r#" size="1""#,
        None => "",
    }
}

/// The answer to an offer of rings that aren't taken.
fn machine_no(offer: &control::Element) -> String {
    format!("<x_idn_machine_no{}/>", small_mark(offer))
}
