//! A session's reader: the receiver's control and metadata messages (§1.5 and the
//! extensions'), on a thread of its own; the session ends when it does.

use super::*;

/// What the reader shares with its session, and its own state.
pub(super) struct Reader {
    w: Arc<Mutex<TcpStream>>,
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
        }
    }

    pub(super) fn spawn(self) {
        std::thread::spawn(move || self.run());
    }

    fn run(self) {
        let Reader {
            w,
            wants,
            low,
            closed,
            cfg,
            metadata,
            keyframe_requests,
            size: reader_size,
            every: reader_every,
            refresh: reader_refresh,
            client,
            sc,
            creds: reader_creds,
            sync: reader_sync,
            trouble_fp: reader_trouble_fp,
            mc_repair,
            pre,
            waiting_first,
            local_ip,
            r,
            link_open,
            peer,
        } = self;
        let (mut pre, mut waiting_first, mut r) = (pre, waiting_first, r);
        // At most 200 re-sent multicast messages a second.
        let mut resend_budget = (Instant::now(), 0u64);
        let mut name = String::new();
        let mut identified = false;
        // When an identify request was last logged (§E.29).
        let mut identify_logged: Option<Instant> = None;
        // When a resume was last logged: at most once a second.
        let mut resume_logged: Option<Instant> = None;
        // This session's key in the identify queue: a receiver that renames itself is
        // still one session, one request (§E.29).
        let session_key = Arc::as_ptr(&client) as usize;
        // The receiver announced `sync/1` (§E.14.2).
        let mut peer_sync = false;
        loop {
            // Frames read during negotiation come first.
            let f = match pre.next() {
                Some(f) => f,
                None => match read_frame(&mut r, &CONTROL_LIMITS) {
                    Ok(Some(f)) => f,
                    _ => break,
                },
            };
            if std::mem::take(&mut waiting_first) {
                let _ = r.get_ref().set_read_timeout(None);
            }
            let Ok(xml) = f.text_payload() else { continue };
            let Some(e) = parse_element(xml) else {
                continue;
            };
            let ext_on = |n: &str| client.ext.lock_ok().has(n);
            match e.name.as_str() {
                "ndi_version" => {
                    let active =
                        crate::ext::Active::negotiate_with(e.attr("x_idn_ext"), cfg.identify);
                    peer_sync = e
                        .attr("x_idn_ext")
                        .is_some_and(|l| l.split_whitespace().any(|t| t == crate::sync::TOKEN));
                    client
                        .plain_ndi
                        .store(e.attr("x_idn_ext").is_none(), Ordering::Relaxed);
                    let hevc = e.attr("sdk").is_some_and(|v| sdk_at_least(v, [4, 2]));
                    client.hevc_ok.store(hevc, Ordering::Relaxed);
                    let color = active.has("color");
                    let said = color.then(|| send_color(&w, &client.color));
                    *client.ext.lock_ok() = active;
                    // Changed meanwhile: whoever changed it didn't know of this receiver.
                    let now = client.color.lock_ok().clone();
                    if let Some(Ok(said)) = said
                        && said != now
                    {
                        let _ = send_color(&w, &client.color);
                    }
                }
                // Extension messages: only acted on when the extension is active (§E.3).
                "x_idn_resume" if ext_on("resume") => {
                    // Same instance = a network blip: our next frame goes out at once
                    // anyway (frames are never held back). Pre-encoded HX cannot make
                    // a keyframe on demand (§E.4).
                    let blip = e.attr("instance") == Some(crate::ext::instance_id());
                    if resume_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                        resume_logged = Some(Instant::now());
                        crate::log::log(&format!(
                            "receiver {name}: resume ({})",
                            if blip { "same sender" } else { "after restart" }
                        ));
                    }
                }
                "x_idn_stats" if ext_on("stats") => {
                    let r = crate::ext::ReceiverReport::parse(&e);
                    let mut last = client.report.lock_ok();
                    let (video, audio) = Adapt::losses(
                        last.as_ref().unwrap_or(&Default::default()),
                        &r,
                        cfg.loss_pct,
                    );
                    if video {
                        client.lossy.fetch_add(1, Ordering::Relaxed);
                    }
                    // Too much lost on the way, or pictures held back at the receiver:
                    // transfers make room (§E.12.5).
                    if last
                        .as_ref()
                        .is_some_and(|l| video || audio || r.v_held > l.v_held)
                    {
                        crate::channel::video_trouble(reader_trouble_fp.as_deref());
                    }
                    *last = Some(r);
                }
                "x_idn_ping" if ext_on("stats") => {
                    let _ = send_text(&w, kind::CONTROL, &crate::ext::pong_for(&e));
                }
                // The receiver asks this source to identify itself (§E.29): taken from an
                // active receiver only (named, its streams enabled), one request kept per
                // receiver session for the application (a newer one replaces it, a
                // renamed receiver included), logged at most once a second per receiver.
                "x_idn_identify"
                    if ext_on("identify")
                        && identified
                        && client.active.load(Ordering::Relaxed) =>
                {
                    let i = crate::ext::Identify::parse(&e);
                    let who = client.name.lock_ok().clone();
                    if identify_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                        identify_logged = Some(Instant::now());
                        crate::log::log(&format!(
                            "receiver {who}: asks this source to identify itself ({} s{})",
                            i.seconds,
                            if i.tone { ", tone" } else { "" }
                        ));
                    }
                    let mut q = client.identify_in.lock_ok();
                    q.retain(|(k, _, _)| *k != session_key);
                    q.push_back((session_key, who, i));
                    while q.len() > IDENTIFY_KEPT {
                        q.pop_front();
                    }
                }
                // A new channel list (§E.21.1); empty = every channel again.
                "x_idn_channels" if ext_on("channels") => {
                    if let Some(w) = wants.lock_ok().as_mut() {
                        w.channels = e.attr("list").and_then(crate::ext::parse_channel_list);
                    }
                }
                // A new size (§E.16.2); 0 x 0 = the full picture again. `adapt/1` has
                // no token of its own: any IDN receiver may ask (an NDI one never does).
                "x_idn_size" if !client.ext.lock_ok().names().is_empty() => {
                    let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u32>().ok());
                    let s = num("width")
                        .zip(num("height"))
                        .filter(|&(w, h)| w > 0 && h > 0);
                    *reader_size.lock_ok() = Some(s);
                }
                // A new picture rate (§E.16.2): one in `n`; 0 or 1 = every picture again.
                // Like `x_idn_size`, from any IDN receiver.
                "x_idn_every" if !client.ext.lock_ok().names().is_empty() => {
                    if let Some(n) = e.attr("n").and_then(|v| v.parse::<u32>().ok()) {
                        let n = (n > 1).then(|| n.min(*EVERY_RANGE.end()));
                        *reader_every.lock_ok() = Some(n);
                    }
                }
                // Messages a receiver lost on encrypted multicast (§E.17.6): from one
                // that took it (`x_idn_mc="1"`, §E.17.2).
                "x_idn_mc_resend" if wants.lock_ok().as_ref().is_some_and(|w| w.mc_encrypted) => {
                    let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u64>().ok());
                    if let (Some((g, repairs, lc)), Some(st), Some(from), Some(n)) =
                        (&mc_repair, num("stream"), num("from"), num("count"))
                    {
                        // At most 200 messages a second per receiver.
                        if resend_budget.0.elapsed() >= Duration::from_secs(1) {
                            resend_budget = (Instant::now(), 0);
                        }
                        let n = n.min(200u64.saturating_sub(resend_budget.1));
                        let r = repairs.get_or_init(|| lc.repairs());
                        for m in g.resend(st as u8, from, n) {
                            resend_budget.1 += 1;
                            if !r.send(st as u8, &m) {
                                break;
                            }
                        }
                    }
                }
                // A receiver without a usable reference picture (§E.15.4): one that
                // asked for regions (`x_idn_regions="1"`, §E.15.1).
                "x_idn_refresh" if wants.lock_ok().as_ref().is_some_and(|w| w.regions) => {
                    if let Some(r) = &reader_refresh {
                        r.store(true, Ordering::Relaxed);
                    }
                }
                // A synced receiver's report (§E.14.4): one that listed `sync/1`.
                "x_idn_sync" if peer_sync => {
                    let num = |k: &str| e.attr(k).and_then(|v| v.parse::<f64>().ok());
                    if let (Some(group), Some(delay)) = (e.attr("group"), num("delay_ms")) {
                        crate::sync::report(
                            reader_sync.0,
                            group,
                            num("need_ms"),
                            delay,
                            num("frame_ms").unwrap_or(0.0),
                            w.clone(),
                        );
                    }
                }
                // A receiver on this machine took the ring (§E.26), or couldn't.
                "x_idn_machine_ok" if ext_on("machine") => {
                    *client.machine_ok.lock_ok() = e.attr("gen").map(str::to_owned);
                    client
                        .machine_gpu
                        .store(e.attr("gpu") == Some("1"), Ordering::Relaxed);
                    client.machine_refused.store(false, Ordering::Relaxed);
                }
                "x_idn_machine_no" if ext_on("machine") => {
                    *client.machine_ok.lock_ok() = None;
                    client.machine_refused.store(true, Ordering::Relaxed);
                }
                n if n.starts_with("x_idn_") => {}
                "ndi_identify" => {
                    name = capped_name(e.attr("name").unwrap_or(""));
                    *client.name.lock_ok() = name.clone();
                    if let Some((keys, fp)) = &link_open
                        && keys.check(&name, fp)
                    {
                        crate::log::log(&format!(
                            "receiver {name}: its link key changed since it last connected (reinstalled, or another device using this name?); connecting anyway"
                        ));
                    }
                    // Sticky secure (§E.8.5): a receiver that encrypted before must not
                    // be served in plain text now.
                    if let Some(sc) = &sc {
                        if let Some(c) = &reader_creds {
                            crate::secure::remember_peer(sc, c, &name);
                        } else if sc.sticky_refuses(&name) {
                            // Held like every refusal (§E.8.5), so that a receiver that
                            // retries at once doesn't storm.
                            log_refusal(&format!(
                                "receiver {name}: encrypted before, refusing plain text (names are not identities: is this another device with the same name?)"
                            ));
                            // Not a receiver any more while held: uncounted.
                            *client.writer.lock_ok() = None;
                            std::thread::sleep(crate::secure::REFUSAL_HOLD);
                            let _ = w.lock_ok().shutdown(std::net::Shutdown::Both);
                            break;
                        }
                    }
                    if !identified {
                        identified = true;
                        let _ = send_text(&w, kind::CONTROL, &control::ndi_identify(&cfg.name));
                        if cfg.hx {
                            let _ = send_text(
                                &w,
                                kind::METADATA,
                                r#"<ndi_capabilities q_change_slow="true"/>"#,
                            );
                        }
                        if !cfg.capabilities.is_empty() {
                            let values: Vec<String> = cfg
                                .capabilities
                                .iter()
                                .map(|(_, v)| v.replace("%IP%", &local_ip))
                                .collect();
                            let a: Vec<(&str, &str)> = cfg
                                .capabilities
                                .iter()
                                .zip(&values)
                                .map(|((k, _), v)| (k.as_str(), v.as_str()))
                                .collect();
                            let _ = send_text(&w, kind::CONTROL, &element("ndi_capabilities", &a));
                        }
                        // The source's combined tally, when something is on.
                        client.tally_hub.greet(&w);
                    }
                }
                "ndi_video" => {
                    // Only a `quality` attribute changes the stream; a keyframe request
                    // carries none (§7.1.4). Pre-encoded HX sources cannot make
                    // keyframes on demand, so requests are only counted.
                    if let Some(q) = e.attr("quality") {
                        low.store(q == "low", Ordering::Relaxed);
                    }
                    if e.attr("request_keyframe") == Some("true") {
                        keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    }
                }
                "ndi_enabled_streams" => {
                    // (Before `active`: never counted as a receiver that needs 4:2:2 for
                    // want of it, §E.16.4, nor as one that takes no pictures until its
                    // first frame.)
                    client
                        .takes_420
                        .store(e.attr("x_idn_420") == Some("1"), Ordering::Relaxed);
                    // (As the session will read it, `parse_wants`: not the attribute by
                    // itself, which a receiver may leave out.)
                    let asked = parse_wants(&e, low.load(Ordering::Relaxed));
                    client.asked_video.store(asked.video, Ordering::Relaxed);
                    client.active.store(true, Ordering::Relaxed);
                    client
                        .no_text
                        .store(e.attr("text") == Some("false"), Ordering::Relaxed);
                    *wants.lock_ok() = Some(asked);
                }
                // The receiver refused this output (§E.10.7) and says why.
                "x_idn_refused" => {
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
                    *client.tally.lock_ok() = t;
                    client.tally_hub.update();
                }
                _ if f.kind == kind::METADATA => {
                    // Bounded by count and by bytes: the newest are kept.
                    let trust = match reader_creds.as_ref().map(|c| c.mode()) {
                        Some("secure/2") => Trust::Site,
                        Some("pair/1") => Trust::Linked,
                        _ => Trust::None,
                    };
                    let mut m = metadata.lock_ok();
                    m.push((name.clone(), xml.to_owned(), trust));
                    metadata_arrived();
                    let mut bytes: usize = m.iter().map(|(n, x, _)| n.len() + x.len()).sum();
                    while m.len() > Sender::METADATA_KEPT
                        || (bytes > Sender::METADATA_BYTES_KEPT && m.len() > 1)
                    {
                        let (n, x, _) = m.remove(0);
                        bytes -= n.len() + x.len();
                    }
                }
                _ => {}
            }
        }
        closed.store(true, Ordering::Relaxed);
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
