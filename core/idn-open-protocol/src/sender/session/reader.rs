//! A session's reader: the receiver's control and metadata messages (§1.5 and the
//! extensions'), on a thread of its own; the session ends when it does.

use super::*;

/// What the reader shares with its session, and its own state.
pub(super) struct Reader {
    w: Arc<Mutex<TcpStream>>,
    /// Where the session waits for its pictures: told when there is something to act on.
    frames: Arc<FrameQueue>,
    wants: Arc<Mutex<Option<Wants>>>,
    low: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    cfg: SenderConfig,
    metadata: HeardMetadata,
    keyframe_requests: Arc<std::sync::atomic::AtomicUsize>,
    /// A size the receiver asks for (`adapt/1`, §E.16.2).
    size: Arc<Mutex<Option<SizeRequest>>>,
    /// A picture rate the receiver asks for (`adapt/1`, §E.16.2).
    every: Arc<Mutex<Option<EveryRequest>>>,
    /// Set when the receiver asks for a whole picture (`regions/1`, §E.15.4).
    refresh: Option<Arc<AtomicBool>>,
    client: Arc<ClientShared>,
    sc: Option<crate::secure::SecureConfig>,
    /// The session's credentials, when encrypted.
    creds: Option<crate::secure::Creds>,
    sync: Arc<SyncMember>,
    /// The receiving device, for slowing file transfers with it (§E.12.5).
    trouble_fp: Option<String>,
    /// Re-sending lost encrypted multicast messages over the link (§E.17.6).
    mc_repair: Option<(
        Arc<crate::mcast::Group>,
        std::cell::OnceCell<crate::link::LinkRepairs>,
        crate::link::LinkConn,
    )>,
    /// Frames read during negotiation: handled first.
    pre: std::vec::IntoIter<crate::frame::Frame>,
    /// A peer that says nothing is dropped after FIRST_MESSAGE.
    waiting_first: bool,
    /// The address this receiver reached, for `%IP%` in ndi_capabilities (§1.5).
    local_ip: String,
    r: io::BufReader<TcpStream>,
    /// Mode open: the receiver's key, checked against the one seen before (§E.11.4).
    link_open: Option<(Arc<crate::link::KeyMemory>, String)>,
    peer: SocketAddr,
    said: Said,
}

/// What one receiver said so far, and when it was last logged: the reader's own state.
struct Said {
    /// Its name (`ndi_identify`), and whether it gave one.
    name: String,
    identified: bool,
    /// It announced `sync/1` (§E.14.2).
    peer_sync: bool,
    /// At most 200 re-sent multicast messages a second: since when, and how many.
    resend_budget: (Instant, u64),
    /// When an identify request was last logged (§E.29).
    identify_logged: Option<Instant>,
    /// When a resume was last logged: at most once a second.
    resume_logged: Option<Instant>,
}

impl Reader {
    /// The reader for the receiver's control and metadata messages, on `sock` after the
    /// frames `pre` read during the start; what it hears goes to `heard`, `metadata` and
    /// `refresh` (`regions/1`).
    pub(super) fn new(
        sock: TcpStream,
        pre: Vec<crate::frame::Frame>,
        cx: &Ctx,
        heard: &Heard,
        metadata: &HeardMetadata,
        refresh: Option<Arc<AtomicBool>>,
        link_open: Option<(Arc<crate::link::KeyMemory>, String)>,
    ) -> Self {
        // Re-sending lost encrypted multicast messages over this link (§E.17.6).
        let mc_repair = cx
            .multicast_announcement
            .as_ref()
            .and_then(|a| a.group.clone())
            .zip(cx.link_conn.clone())
            .map(|(g, lc)| {
                (
                    g,
                    std::cell::OnceCell::<crate::link::LinkRepairs>::new(),
                    lc,
                )
            });
        let pre = pre.into_iter();
        // A peer that connects and says nothing is dropped after FIRST_MESSAGE.
        let waiting_first = pre.len() == 0 && sock.set_read_timeout(Some(FIRST_MESSAGE)).is_ok();
        // The address this receiver reached, for `%IP%` in ndi_capabilities (§1.5).
        let local_ip = cx
            .link_conn
            .as_ref()
            .and_then(|l| l.local_ip())
            .or_else(|| sock.local_addr().ok().map(|a| a.ip()))
            .map(|ip| ip.to_string())
            .unwrap_or_default();
        let cfg = cx.cfg.clone();
        Reader {
            w: cx.w.clone(),
            frames: cx.frames.0.clone(),
            wants: heard.wants.clone(),
            low: heard.low.clone(),
            closed: heard.closed.clone(),
            sc: cfg.secure.clone(),
            cfg,
            metadata: metadata.clone(),
            keyframe_requests: heard.keyframe_requests.clone(),
            size: heard.size_req.clone(),
            every: heard.every_req.clone(),
            refresh,
            client: cx.client.clone(),
            creds: cx.session_creds.clone(),
            sync: cx.sync_member.clone(),
            trouble_fp: cx.trouble_fp.clone(),
            mc_repair,
            pre,
            waiting_first,
            local_ip,
            r: io::BufReader::new(sock),
            link_open,
            peer: cx.peer,
            said: Said {
                name: String::new(),
                identified: false,
                peer_sync: false,
                resend_budget: (Instant::now(), 0),
                identify_logged: None,
                resume_logged: None,
            },
        }
    }

    pub(super) fn spawn(self) {
        std::thread::spawn(move || self.run());
    }

    fn run(mut self) {
        while let Some(f) = self.next_message() {
            if !self.on_message(&f) {
                break;
            }
        }
        self.closed.store(true, Ordering::Relaxed);
    }

    /// The receiver's next message, those read during negotiation first; `None` at the
    /// connection's end.
    fn next_message(&mut self) -> Option<crate::frame::Frame> {
        let f = match self.pre.next() {
            Some(f) => f,
            None => read_frame(&mut self.r, &CONTROL_LIMITS).ok().flatten()?,
        };
        if std::mem::take(&mut self.waiting_first) {
            let _ = self.r.get_ref().set_read_timeout(None);
        }
        Some(f)
    }

    /// Whether the receiver takes extension `n`.
    fn ext_on(&self, n: &str) -> bool {
        self.client.ext.lock_ok().has(n)
    }

    /// Whether it is an IDN receiver: it takes any extension.
    fn is_idn(&self) -> bool {
        !self.client.ext.lock_ok().names().is_empty()
    }

    /// Whether what the receiver asked for with its streams says so.
    fn asked(&self, f: impl Fn(&Wants) -> bool) -> bool {
        self.wants.lock_ok().as_ref().is_some_and(f)
    }

    /// One message of the receiver's. False when the session ends by it.
    fn on_message(&mut self, f: &crate::frame::Frame) -> bool {
        let Ok(xml) = f.text_payload() else {
            return true;
        };
        let Some(e) = parse_element(xml) else {
            return true;
        };
        match e.name.as_str() {
            "ndi_version" => self.on_version(&e),
            // Extension messages: only acted on when the extension is active (§E.3).
            "x_idn_resume" if self.ext_on("resume") => self.on_resume(&e),
            "x_idn_stats" if self.ext_on("stats") => self.on_stats(&e),
            "x_idn_ping" if self.ext_on("stats") => {
                let _ = send_text(&self.w, kind::CONTROL, &crate::ext::pong_for(&e));
            }
            // From an active receiver only: named, its streams enabled.
            "x_idn_identify"
                if self.ext_on("identify")
                    && self.said.identified
                    && self.client.active.load(Ordering::Relaxed) =>
            {
                self.on_identify_request(&e)
            }
            // A new channel list (§E.21.1); empty = every channel again.
            "x_idn_channels" if self.ext_on("channels") => {
                if let Some(w) = self.wants.lock_ok().as_mut() {
                    w.channels = e.attr("list").and_then(crate::ext::parse_channel_list);
                }
            }
            // A new size (§E.16.2); 0 x 0 = the full picture again. `adapt/1` has
            // no token of its own: any IDN receiver may ask (an NDI one never does).
            "x_idn_size" if self.is_idn() => {
                let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u32>().ok());
                let s = num("width")
                    .zip(num("height"))
                    .filter(|&(w, h)| w > 0 && h > 0);
                *self.size.lock_ok() = Some(s);
            }
            // A new picture rate (§E.16.2): one in `n`; 0 or 1 = every picture again.
            // Like `x_idn_size`, from any IDN receiver.
            "x_idn_every" if self.is_idn() => {
                if let Some(n) = e.attr("n").and_then(|v| v.parse::<u32>().ok()) {
                    let n = (n > 1).then(|| n.min(*EVERY_RANGE.end()));
                    *self.every.lock_ok() = Some(n);
                }
            }
            // From one that took encrypted multicast (`x_idn_mc="1"`, §E.17.2).
            "x_idn_mc_resend" if self.asked(|w| w.mc_encrypted) => self.on_mc_resend(&e),
            // A receiver without a usable reference picture (§E.15.4): one that
            // asked for regions (`x_idn_regions="1"`, §E.15.1).
            "x_idn_refresh" if self.asked(|w| w.regions) => {
                if let Some(r) = &self.refresh {
                    r.store(true, Ordering::Relaxed);
                }
            }
            // From one that listed `sync/1`.
            "x_idn_sync" if self.said.peer_sync => self.on_sync(&e),
            // A receiver on this machine took the ring (§E.26), or couldn't.
            // (Marked `size`: the rings of the smaller size it asked for.)
            "x_idn_machine_ok" if self.ext_on("machine") && e.attr("size").is_some() => {
                *self.client.small_ok.lock_ok() = e.attr("gen").map(str::to_owned);
                self.client
                    .small_gpu
                    .store(e.attr("gpu") == Some("1"), Ordering::Relaxed);
                self.client.small_refused.store(false, Ordering::Relaxed);
            }
            "x_idn_machine_no" if self.ext_on("machine") && e.attr("size").is_some() => {
                *self.client.small_ok.lock_ok() = None;
                self.client.small_refused.store(true, Ordering::Relaxed);
            }
            "x_idn_machine_ok" if self.ext_on("machine") => {
                self.client
                    .machine_gpu
                    .store(e.attr("gpu") == Some("1"), Ordering::Relaxed);
                self.client.machine_gpu_sixteen.store(
                    crate::machine::gpu_depth(&e) == crate::picture::Depth::Sixteen,
                    Ordering::Relaxed,
                );
                self.client.machine_refused.store(false, Ordering::Relaxed);
                // (Generations count from 1.)
                let generation = e.attr("gen").and_then(|g| g.parse().ok()).unwrap_or(0);
                self.client.machine_ok.store(generation, Ordering::Relaxed);
                self.frames.poke();
            }
            "x_idn_machine_no" if self.ext_on("machine") => {
                self.client.machine_ok.store(0, Ordering::Relaxed);
                self.client.machine_refused.store(true, Ordering::Relaxed);
                self.frames.poke();
            }
            n if n.starts_with("x_idn_") => {}
            "ndi_identify" => return self.on_identify(&e),
            "ndi_video" => {
                // Only a `quality` attribute changes the stream; a keyframe request
                // carries none (§7.1.4). Pre-encoded HX sources cannot make
                // keyframes on demand, so requests are only counted.
                if let Some(q) = e.attr("quality") {
                    self.low.store(q == "low", Ordering::Relaxed);
                }
                if e.attr("request_keyframe") == Some("true") {
                    self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                }
            }
            "ndi_enabled_streams" => self.on_streams(&e),
            // The receiver refused this output (§E.10.7) and says why.
            "x_idn_refused" => {
                let peer = self.peer;
                log_refusal(&format!(
                    "receiver {peer}: refused this output: {}",
                    e.attr("reason").unwrap_or("no reason given")
                ));
            }
            "ndi_tally" => {
                let t = (
                    e.attr("on_program") == Some("true"),
                    e.attr("on_preview") == Some("true"),
                );
                // The combined tally, echoed to every receiver when it changes
                // (§1.4).
                *self.client.tally.lock_ok() = t;
                self.client.tally_hub.update();
            }
            _ if f.kind == kind::METADATA => self.on_metadata(xml),
            _ => {}
        }
        true
    }

    /// `ndi_version`: the extensions agreed, and the colours said to one that takes them.
    fn on_version(&mut self, e: &crate::control::Element) {
        let active = crate::ext::Active::negotiate_with(e.attr("x_idn_ext"), self.cfg.identify);
        self.said.peer_sync = crate::ext::lists(e, crate::sync::TOKEN);
        self.client
            .plain_ndi
            .store(e.attr("x_idn_ext").is_none(), Ordering::Relaxed);
        let hevc = e.attr("sdk").is_some_and(|v| sdk_at_least(v, [4, 2]));
        self.client.hevc_ok.store(hevc, Ordering::Relaxed);
        let roads = crate::ext::lists(e, crate::roads::TOKEN);
        self.client.takes_roads.store(roads, Ordering::Relaxed);
        let color = active.has("color");
        let said = color.then(|| send_color(&self.w, &self.client.color));
        *self.client.ext.lock_ok() = active;
        // Changed meanwhile: whoever changed it didn't know of this receiver.
        let now = self.client.color.lock_ok().clone();
        if let Some(Ok(said)) = said
            && said != now
        {
            let _ = send_color(&self.w, &self.client.color);
        }
    }

    /// `x_idn_resume` (§E.4): only logged.
    fn on_resume(&mut self, e: &crate::control::Element) {
        let name = &self.said.name;
        // Same instance = a network blip: our next frame goes out at once
        // anyway (frames are never held back). Pre-encoded HX cannot make
        // a keyframe on demand (§E.4).
        let blip = e.attr("instance") == Some(crate::ext::instance_id());
        if self
            .said
            .resume_logged
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.said.resume_logged = Some(Instant::now());
            crate::log::log(&format!(
                "receiver {name}: resume ({})",
                if blip { "same sender" } else { "after restart" }
            ));
        }
    }

    /// `x_idn_stats`: the receiver's report (§E.5), and what it lost since the last.
    fn on_stats(&self, e: &crate::control::Element) {
        let r = crate::ext::ReceiverReport::parse(e);
        let mut last = self.client.report.lock_ok();
        let (video, audio) = Adapt::losses(
            last.as_ref().unwrap_or(&Default::default()),
            &r,
            self.cfg.loss_pct,
        );
        if video {
            self.client.lossy.fetch_add(1, Ordering::Relaxed);
        }
        // Too much lost on the way, or pictures held back at the receiver:
        // transfers make room (§E.12.5).
        if last
            .as_ref()
            .is_some_and(|l| video || audio || r.v_held > l.v_held)
        {
            crate::channel::video_trouble(self.trouble_fp.as_deref());
        }
        *last = Some(r);
    }

    /// The receiver asks this source to identify itself (§E.29): one request kept per receiver
    /// session for the application (a newer one replaces it, a renamed receiver included),
    /// logged at most once a second per receiver.
    fn on_identify_request(&mut self, e: &crate::control::Element) {
        // This session's key in the queue: a receiver that renames itself is still one session,
        // one request.
        let session_key = Arc::as_ptr(&self.client) as usize;
        let i = crate::ext::Identify::parse(e);
        let who = self.client.name.lock_ok().clone();
        if self
            .said
            .identify_logged
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.said.identify_logged = Some(Instant::now());
            crate::log::log(&format!(
                "receiver {who}: asks this source to identify itself ({} s{})",
                i.seconds,
                if i.tone { ", tone" } else { "" }
            ));
        }
        let mut q = self.client.identify_in.lock_ok();
        q.retain(|(k, _, _)| *k != session_key);
        q.push_back((session_key, who, i));
        while q.len() > IDENTIFY_KEPT {
            q.pop_front();
        }
    }

    /// Messages a receiver lost on encrypted multicast (§E.17.6), sent again over the link.
    fn on_mc_resend(&mut self, e: &crate::control::Element) {
        let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u64>().ok());
        if let (Some((g, repairs, lc)), Some(st), Some(from), Some(n)) =
            (&self.mc_repair, num("stream"), num("from"), num("count"))
        {
            // At most 200 messages a second per receiver.
            if self.said.resend_budget.0.elapsed() >= Duration::from_secs(1) {
                self.said.resend_budget = (Instant::now(), 0);
            }
            let n = n.min(200u64.saturating_sub(self.said.resend_budget.1));
            let r = repairs.get_or_init(|| lc.repairs());
            for m in g.resend(st as u8, from, n) {
                self.said.resend_budget.1 += 1;
                if !r.send(st as u8, &m) {
                    break;
                }
            }
        }
    }

    /// A synced receiver's report (§E.14.4).
    fn on_sync(&self, e: &crate::control::Element) {
        let num = |k: &str| e.attr(k).and_then(|v| v.parse::<f64>().ok());
        if let (Some(group), Some(delay)) = (e.attr("group"), num("delay_ms")) {
            crate::sync::report(
                self.sync.0,
                self.creds.is_some(),
                group,
                num("need_ms"),
                delay,
                num("frame_ms").unwrap_or(0.0),
                self.w.clone(),
            );
        }
    }

    /// `ndi_identify`: the receiver's name, and this source's in answer to the first. False
    /// when the receiver isn't served in plain text.
    fn on_identify(&mut self, e: &crate::control::Element) -> bool {
        self.said.name = capped_name(e.attr("name").unwrap_or(""));
        let name = &self.said.name;
        *self.client.name.lock_ok() = name.clone();
        if let Some((keys, fp)) = &self.link_open
            && keys.check(name, fp)
        {
            crate::log::log(&format!(
                "receiver {name}: its link key changed since it last connected (reinstalled, or another device using this name?); connecting anyway"
            ));
        }
        // Sticky secure (§E.8.5): a receiver that encrypted before must not
        // be served in plain text now.
        if let Some(sc) = &self.sc {
            if let Some(c) = &self.creds {
                crate::secure::remember_peer(sc, c, name);
            } else if sc.sticky_refuses(name) {
                // Held like every refusal (§E.8.5), so that a receiver that
                // retries at once doesn't storm.
                log_refusal(&format!(
                    "receiver {name}: encrypted before, refusing plain text (names are not identities: is this another device with the same name?)"
                ));
                // Not a receiver any more while held: uncounted.
                *self.client.writer.lock_ok() = None;
                std::thread::sleep(crate::secure::REFUSAL_HOLD);
                let _ = self.w.lock_ok().shutdown(std::net::Shutdown::Both);
                return false;
            }
        }
        if !self.said.identified {
            self.said.identified = true;
            let _ = send_text(
                &self.w,
                kind::CONTROL,
                &control::ndi_identify(&self.cfg.name),
            );
            if self.cfg.hx {
                let _ = send_text(
                    &self.w,
                    kind::METADATA,
                    r#"<ndi_capabilities q_change_slow="true"/>"#,
                );
            }
            if !self.cfg.capabilities.is_empty() {
                let values: Vec<String> = self
                    .cfg
                    .capabilities
                    .iter()
                    .map(|(_, v)| v.replace("%IP%", &self.local_ip))
                    .collect();
                let a: Vec<(&str, &str)> = self
                    .cfg
                    .capabilities
                    .iter()
                    .zip(&values)
                    .map(|((k, _), v)| (k.as_str(), v.as_str()))
                    .collect();
                let _ = send_text(&self.w, kind::CONTROL, &element("ndi_capabilities", &a));
            }
            // The source's combined tally, when something is on.
            self.client.tally_hub.greet(&self.w);
        }
        true
    }

    /// `ndi_enabled_streams`: what the receiver takes (§1.5).
    fn on_streams(&self, e: &crate::control::Element) {
        // (Before `active`: never counted as a receiver that needs 4:2:2 for
        // want of it, §E.16.4, nor as one that takes no pictures until its
        // first frame.)
        self.client
            .takes_420
            .store(e.attr("x_idn_420") == Some("1"), Ordering::Relaxed);
        // (As the session will read it, `parse_wants`: not the attribute by
        // itself, which a receiver may leave out.)
        let asked = parse_wants(e, self.low.load(Ordering::Relaxed));
        self.client
            .asked_video
            .store(asked.video, Ordering::Relaxed);
        // (Before `active` too: its session on a second network isn't another receiver.)
        let road = e.attr(crate::roads::ROAD).unwrap_or("");
        *self.client.road.lock_ok() = road.chars().take(crate::roads::MOST_ROAD).collect();
        self.client.active.store(true, Ordering::Relaxed);
        self.client
            .no_text
            .store(e.attr("text") == Some("false"), Ordering::Relaxed);
        *self.wants.lock_ok() = Some(asked);
        self.frames.poke();
    }

    /// Metadata, for the application. Bounded by count and by bytes: the newest are kept.
    fn on_metadata(&self, xml: &str) {
        let trust = match self.creds.as_ref().map(|c| c.mode()) {
            Some("secure/2") => Trust::Site,
            Some("pair/1") => Trust::Linked,
            _ => Trust::None,
        };
        let mut m = self.metadata.lock_ok();
        m.push((self.said.name.clone(), xml.to_owned(), trust));
        metadata_arrived();
        let mut bytes: usize = m.iter().map(|(n, x, _)| n.len() + x.len()).sum();
        while m.len() > Sender::METADATA_KEPT
            || (bytes > Sender::METADATA_BYTES_KEPT && m.len() > 1)
        {
            let (n, x, _) = m.remove(0);
            bytes -= n.len() + x.len();
        }
    }
}

/// The longest receiver name kept, in characters: longer ones are cut (a name is
/// `HOST (name)`, far shorter; this only bounds what a peer can make the sender hold).
const MAX_NAME_CHARS: usize = 256;

/// `name`, cut to [`MAX_NAME_CHARS`] characters.
fn capped_name(name: &str) -> String {
    match name.char_indices().nth(MAX_NAME_CHARS) {
        Some((at, _)) => name[..at].to_owned(),
        None => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_names_are_cut_on_a_character() {
        assert_eq!(super::capped_name("HOST (A)"), "HOST (A)");
        let long = "é".repeat(300);
        let cut = super::capped_name(&long);
        assert_eq!(cut.chars().count(), super::MAX_NAME_CHARS);
        assert!(long.starts_with(&cut));
    }
}
