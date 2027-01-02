//! The stages of a session's frame loop: whether trust moved on, health reports, this
//! machine's rings, sending on the path, the codec, and opening the media path again.

use super::*;
use crate::picture::Depth;

/// Whether the session should end because trust moved on, once a second: site trust
/// became available to a receiver of our site that connected before we were enrolled (it
/// reconnects with it, §E.10.7), or "require encryption" was switched on (locally or by
/// the site) for an unencrypted session (the receiver is refused when it reconnects).
pub(super) fn trust_moved_on(cx: &Ctx, receiver_ca: &Option<String>) -> bool {
    let Ctx {
        cfg,
        peer,
        session_creds,
        secure,
        ..
    } = *cx;
    let using_site = session_creds
        .as_ref()
        .is_some_and(|c| c.mode() == "secure/2");
    let our_ca = cfg
        .secure
        .as_ref()
        .and_then(|s| s.site.as_ref())
        .and_then(|s| s.ca_id());
    if !using_site && our_ca.is_some() && our_ca == *receiver_ca {
        crate::log::log(&format!(
            "receiver {peer}: site trust is now available; closing the session so it reconnects with it"
        ));
        return true;
    }
    if !secure && cfg.secure.as_ref().is_some_and(|s| s.requires()) {
        crate::log::log(&format!(
            "receiver {peer}: \"require encryption\" is now on; closing the unencrypted session"
        ));
        return true;
    }
    false
}

/// Health reporting (§E.5): the pictures sent since the last report, those encoded for
/// this receiver and their encode time, and their bytes; a report about once a second.
pub(super) struct Health {
    pub(super) frames: u64,
    pub(super) enc: f64,
    pub(super) bytes: u64,
    pub(super) tx: u64,
    /// The multicast stream's messages of sound, sent while this receiver was on it.
    pub(super) group_sound: u64,
    pub(super) since: Instant,
}

impl Health {
    pub(super) fn new() -> Health {
        Health {
            frames: 0,
            enc: 0.0,
            bytes: 0,
            tx: 0,
            group_sound: 0,
            since: Instant::now(),
        }
    }

    /// A frame with a picture sent, of `bytes`; encoded for this receiver from `encoding`.
    pub(super) fn picture(&mut self, encoding: Option<Instant>, bytes: usize) {
        if let Some(t) = encoding {
            self.frames += 1;
            self.enc += t.elapsed().as_secs_f64();
        }
        self.bytes += bytes as u64;
        self.tx += 1;
    }

    /// What the multicast stream sent while this receiver was on it (`s`): sent to it, its
    /// pictures encoded by the stream, not for it.
    pub(super) fn group(&mut self, s: &GroupShare) {
        self.bytes += s.video_bytes;
        self.tx += s.pictures;
        self.group_sound += s.audio_messages;
    }

    /// The report, once a second, to a receiver that takes them (`stats`): `quality` its
    /// own, `group_quality` the multicast stream's while it is on it.
    pub(super) fn report(&mut self, cx: &Ctx, quality: u8, group_quality: Option<u8>) {
        if !cx.client.ext.lock_ok().has("stats") || self.since.elapsed() < Duration::from_secs(1) {
            return;
        }
        let secs = self.since.elapsed().as_secs_f64();
        let report = crate::ext::SenderReport {
            v_tx: self.tx,
            v_skipped: cx.client.skipped.load(Ordering::Relaxed),
            enc_ms: self.enc * 1000.0 / self.frames.max(1) as f64,
            q: quality,
            group_q: group_quality,
            group_a_tx: group_quality.map(|_| self.group_sound),
            mbps: self.bytes as f64 * 8.0 / secs / 1e6,
            // (The source's own count, for all its receivers: seen at the receiver too.)
            shq_encodes: Some(cx.cache.shq.encodes()),
        };
        let _ = send_text(cx.w, kind::CONTROL, &report.to_xml());
        (self.frames, self.enc, self.bytes, self.since) = (0, 0.0, 0, Instant::now());
    }
}

/// This machine's rings for one receiver (§E.26), as its session uses them: the use of them it
/// keeps, the generation offered, and the one taken with whether its pictures left the
/// connection yet (from the first one written in the rings after the receiver took them, told
/// with `x_idn_machine_from`: before it, the receiver had them over the connection). Its sound
/// is handed over by the thread that sends it ([`SoundSide`]).
pub(super) struct Rings<'a> {
    /// (Before `ring_use`: dropped before it.)
    pub(super) take: Option<Take<&'a MachineRings>>,
    pub(super) ring_use: Option<RingUse<&'a MachineRings>>,
    /// Its pictures come from these rings, not from a smaller size's nor the connection
    /// (as the last picture went): only then it counts as reading pictures here.
    pub(super) reads_pictures: bool,
    /// The rings of the smaller size it asked for, and whether the last picture was one of
    /// those left out for it (one in N).
    pub(super) small: SmallRings,
    pub(super) left_out: bool,
    pub(super) offered: Option<u64>,
    pub(super) switched: (u64, bool),
}

impl<'a> Rings<'a> {
    /// Between two pictures, and before each: the rings kept for a receiver that can take
    /// them (on this machine, `machine/2`, not refused, off multicast), the sound ring its
    /// sound asked for made, and both offered. Whether it can.
    pub(super) fn keep(
        &mut self,
        cx: &Ctx<'a>,
        wn: &Wants,
        path: &Option<Path>,
    ) -> io::Result<bool> {
        let Ctx {
            client,
            cache,
            this_machine,
            ..
        } = *cx;
        if client.machine_refused.load(Ordering::Relaxed) {
            // Refused (another account outside the trusted group, or not wanted): the rings
            // aren't kept for it. Taken again later, they are handed over again with a new
            // `x_idn_machine_from`.
            self.take = None;
            self.ring_use = None;
            self.switched = (0, false);
        }
        let can = this_machine
            && !matches!(path, Some(Path::Multicast))
            && client.ext.lock_ok().has("machine")
            && !client.machine_refused.load(Ordering::Relaxed);
        if !can {
            self.small.leave(cx, true)?;
            return Ok(false);
        }
        if self
            .ring_use
            .as_ref()
            .is_none_or(|u| u.precise != wn.precise)
        {
            self.ring_use = Some(RingUse::new(&cache.machine, wn.precise));
        }
        cache.machine.ready_sound();
        if wn.audio || (wn.video && self.reads_pictures) {
            self.offer(cx);
        }
        self.count_reader(cx, wn);
        Ok(true)
    }

    /// Offers the rings once there is something in them, and again when they changed. (By
    /// the sound's side: its sound stays on the connection until the receiver took them.)
    fn offer(&mut self, cx: &Ctx) {
        let rings = &cx.cache.machine;
        if rings.generation().is_some_and(|g| self.offered != Some(g))
            && let Some((generation, offer)) = rings.offer()
            && cx.side.offer(generation, &offer)
        {
            self.offered = Some(generation);
        }
    }

    /// Counts the receiver as reading pictures from the rings while it does. Gives the
    /// generation it took, if it is the one offered. (With sound alone it counts as neither:
    /// counted as reading the samples, it kept the pictures that are only on the GPU out of
    /// the rings for the others.)
    fn count_reader(&mut self, cx: &Ctx<'a>, wn: &Wants) -> Option<u64> {
        let generation = self.offered?;
        let taken = cx.client.machine_ok.load(Ordering::Relaxed) == generation;
        let mode = (taken && wn.video && self.reads_pictures).then(|| takes_on_gpu(cx.client));
        if self.take.as_ref().map(|t| t.gpu) != mode {
            self.take = mode.map(|gpu| Take::new(&cx.cache.machine, gpu));
        }
        taken.then_some(generation)
    }
}

/// What a receiver on this machine takes on the GPU, if it takes pictures there.
fn takes_on_gpu(client: &ClientShared) -> Option<Depth> {
    client.machine_gpu.load(Ordering::Relaxed).then(|| {
        if client.machine_gpu_sixteen.load(Ordering::Relaxed) {
            Depth::Sixteen
        } else {
            Depth::Eight
        }
    })
}

/// Whether picture `seq` of `rings` is in their GPU ring in 16 bits (§E.27).
fn sixteen_on_gpu(rings: &MachineRings, seq: u64) -> bool {
    #[cfg(feature = "gpu")]
    let there = rings.has_sixteen_on_gpu(seq);
    #[cfg(not(feature = "gpu"))]
    let there = {
        let _ = (rings, seq);
        false
    };
    there
}

/// Whether `rings` may have `f`'s picture, or a later one, on the GPU in 16 bits.
fn deep_until_now(rings: &MachineRings, f: &Arc<MediaFrame>) -> bool {
    #[cfg(feature = "gpu")]
    let deep = rings.sixteen_from(f);
    #[cfg(not(feature = "gpu"))]
    let deep = {
        let _ = (rings, f);
        false
    };
    deep
}

/// A receiver on this machine that took the rings (§E.26): the picture goes through them,
/// written once for every such receiver, the receiver's watcher woken by the doorbell;
/// nothing for it goes on the connection. Not for what the rings don't carry (HX video,
/// fields, multicast). A picture above 8 bits goes as its 8-bit planes, with the 16-bit ones
/// beside them for the receivers that asked for them, or in 16 bits on the GPU while every
/// receiver reading there takes them so (§E.27). A smaller picture asked for comes from that
/// size's rings ([`SmallRings`]); above 8 bits for a receiver that asked for that, over the
/// connection. Gives what is left for the connection, when the rings carry anything.
pub(super) fn through_rings<'a>(
    cx: &Ctx<'a>,
    wn: &Wants,
    f: &Arc<MediaFrame>,
    path: &Option<Path>,
    rings: &mut Rings<'a>,
    regions: &mut Option<Regions>,
) -> io::Result<Option<Wants>> {
    rings.left_out = false;
    if !rings.keep(cx, wn, path)? {
        return Ok(None);
    }
    let Ctx {
        client, cache, w, ..
    } = *cx;
    let mut via_machine: Option<Wants> = None;
    let mut small = SmallSent::No;
    let on_gpu = takes_on_gpu(client);
    let picture = wn.video && f.hx_video.is_none() && !f.planes.is_empty() && !f.interlaced;
    let size = target_size(f, wn);
    let smaller = picture && size != (f.width, f.height);
    if smaller {
        if small_over_connection(client, wn, f) {
            rings.small.leave(cx, true)?;
            SmallWay::Connection.set(client);
        } else {
            let key = SmallKey {
                size,
                every: wn.every.unwrap_or(1),
            };
            small = rings.small.serve(cx, f, key)?;
        }
        // The full picture's rings give way: once the smaller one's took over (which
        // told the receiver), or at once when nothing will.
        if rings.switched.1 && rings.small.on() {
            rings.switched.1 = false;
        } else if rings.switched.1 && small_over_connection(client, wn, f) {
            rings.switched.1 = false;
            let generation = rings.switched.0;
            send_text(
                w,
                kind::CONTROL,
                &format!(r#"<x_idn_machine_from gen="{generation}" pic="off"/>"#),
            )?;
        }
    }
    // (A smaller one just asked for: these go on until its rings are taken.)
    let from_here = picture && (!smaller || rings.switched.1);
    if picture {
        rings.reads_pictures = from_here;
        if !from_here {
            rings.take = None;
        } else if !rings.small.on() && SmallWay::of(client) != SmallWay::Samples {
            SmallWay::Full.set(client);
        }
    }
    let pic = if from_here {
        match cache.machine.picture(f) {
            // Written without the 16-bit planes this receiver asked for (before it
            // came, or too large with them): over the connection, until its pictures
            // come from the ring. (From then on taken as it is: over the connection
            // it would come twice.)
            InRing::At(seq)
                if wn.precise
                    && f.precise.is_some()
                    && !rings.switched.1
                    && !cache.machine.has_precise(seq)
                    && !(on_gpu == Some(Depth::Sixteen) && sixteen_on_gpu(&cache.machine, seq)) =>
            {
                InRing::No
            }
            pic => pic,
        }
    } else {
        InRing::No
    };
    if from_here {
        rings.offer(cx);
    }
    if let Some(generation) = rings.count_reader(cx, wn)
        && pic.there()
    {
        if rings.switched.0 != generation {
            rings.switched = (generation, false);
        }
        // (One that takes 8 bits on the GPU, counted only now: the pictures put
        // there until then may have 16. Over the connection until the next.)
        let eight = rings
            .take
            .as_ref()
            .is_some_and(|t| t.gpu == Some(Depth::Eight));
        let misread = eight && deep_until_now(&cache.machine, f);
        if let (InRing::At(seq), false) = (pic, rings.switched.1)
            && !misread
        {
            send_text(
                w,
                kind::CONTROL,
                &format!(r#"<x_idn_machine_from gen="{generation}" pic="{seq}"/>"#),
            )?;
            rings.switched.1 = true;
        }
        let passed = pic == InRing::Stale;
        let pic = rings.switched.1;
        client.ring_pictures.store(pic, Ordering::Relaxed);
        if pic {
            // (A smaller size's rings had its pictures until this one.)
            if !smaller {
                rings.small.leave(cx, false)?;
                SmallWay::Full.set(client);
            }
            // (Its samples were taken back before anyone read them: passed over, not sent.)
            if from_here && f.planes.taken_back() && passed {
                client.passed_over(1);
            } else {
                client.totals.video_frames.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(r) = regions.as_mut() {
                r.sent = None; // the next picture on the connection is whole
            }
        }
        via_machine = Some(Wants {
            video: wn.video && !pic,
            ..wn.clone()
        });
    }
    // The full picture asked for again: from the smaller one's rings until these are
    // taken, which need its samples to be offered.
    if picture && !smaller && rings.small.on() {
        small = rings.small.go_on(cx, f);
        SmallWay::Samples.set(client);
    }
    if small != SmallSent::No {
        client.ring_pictures.store(false, Ordering::Relaxed);
        if small == SmallSent::Yes {
            client.totals.video_frames.fetch_add(1, Ordering::Relaxed);
            if let Some(r) = regions.as_mut() {
                r.sent = None; // the next picture on the connection is whole
            }
        }
        via_machine = Some(Wants {
            video: false,
            ..via_machine.unwrap_or_else(|| wn.clone())
        });
    }
    rings.left_out = small == SmallSent::LeftOut;
    Ok(via_machine)
}

/// Whether a smaller picture goes to a receiver on this machine over the connection: it
/// couldn't take that size's rings, or wants this one above 8 bits, which they don't carry.
/// (Above 8 bits in memory or on the GPU only: by the samples alone it went back and forth
/// as they were wanted for the one and not for the other.)
pub(super) fn small_over_connection(client: &ClientShared, wn: &Wants, f: &MediaFrame) -> bool {
    client.small_refused.load(Ordering::Relaxed) || (wn.precise && crate::sender::hub::is_deep(f))
}

/// What a path keeps between pictures: UDP's message sequence and its packet buffers, the
/// link's abandoned frames seen, and since when UDP sends have been failing.
#[derive(Default)]
pub(super) struct PathCounters {
    pub(super) vseq: u16,
    /// UDP's packets, reused from message to message (no allocation per packet).
    pub(super) udp_packets: udp::Packets,
    pub(super) abandoned_seen: u64,
    pub(super) udp_failing_since: Option<Instant>,
    /// What ended the pictures' writing on a path of its own (multi-TCP, UDP): looked at
    /// before the next picture, with what the receiver wants by then.
    pub(super) fault: Option<io::Error>,
    /// On multicast: where the stream's counts were when this receiver last looked
    /// ([`group_share`]).
    pub(super) mc_seen: Option<[[u64; 3]; 3]>,
}

impl Path {
    /// Why it can't go on, once it can't (its connection failed): pictures and sound alike.
    pub(super) fn failed(&self) -> Option<String> {
        match self {
            Path::Link(m) => m.failed().map(|r| format!("link media: {r}")),
            Path::Squic(s) => s.failed().map(|r| format!("secure QUIC media: {r}")),
            Path::Quic { failed, .. } => failed.lock_ok().clone(),
            // (A failed write there is told by who writes: [`send_on_path`].)
            Path::Inline | Path::Udp { .. } | Path::Tcp { .. } | Path::Multicast => None,
        }
    }
}

/// Asks the shared encoder of the receiver's video, if it has one, for a keyframe.
pub(super) fn ask_keyframe(client: &ClientShared) {
    if let Some(slot) = client.slot.lock_ok().as_ref() {
        slot.keyframe.store(true, Ordering::Relaxed);
    }
}

/// A picture of the receiver's compressed video is lost, or may be: what follows builds on it,
/// so the video, if it had started, starts again on a keyframe (§7.1.4), asked for at once
/// (nothing asked, and the receiver waited for the next one on the encoder's own interval).
pub(super) fn from_a_keyframe(client: &ClientShared, hx_started: &mut bool) {
    if std::mem::take(hx_started) {
        ask_keyframe(client);
    }
}

/// Picture `f`, or part of it, is lost: counted (§E.5 `v_skipped`), and compressed video starts
/// again.
fn picture_lost(client: &ClientShared, f: &MediaFrame, hx_started: &mut bool) {
    client.skipped.fetch_add(1, Ordering::Relaxed);
    if f.hx_video.is_some() {
        from_a_keyframe(client, hx_started);
    }
}

/// A picture's messages (`msgs`; none: nothing to send) on the receiver's path. Gives whether
/// it got through (not skipped as the receiver is behind, §E.5 `v_skipped`).
/// `regions_whole`: under changed regions, whether the picture is whole (§E.15.3).
/// An error is the control connection's; the path's own is left in `counters`
/// ([`PathCounters::fault`]).
pub(super) fn send_on_path(
    cx: &Ctx,
    path: &mut Path,
    f: &MediaFrame,
    msgs: Vec<Vec<u8>>,
    regions_whole: Option<bool>,
    counters: &mut PathCounters,
    hx_started: &mut bool,
) -> io::Result<bool> {
    let Ctx {
        client,
        w,
        side,
        sync_member,
        trouble_fp,
        ..
    } = *cx;
    if msgs.is_empty() {
        return Ok(true);
    }
    match path {
        Path::Link(m) => {
            // Per-frame streams (§E.13.2): two frame periods to arrive, or the
            // receiver's sync delay if that is longer.
            let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
            if fps > 0.0 {
                let two = Duration::from_secs_f64(2.0 / fps);
                let synced = crate::sync::member_delay(sync_member.0).unwrap_or_default();
                m.set_deadline(two.max(synced));
            }
            // Frames abandoned at their deadline count as skipped (§E.5).
            let gone = m.abandoned();
            if gone > counters.abandoned_seen {
                client
                    .skipped
                    .fetch_add(gone - counters.abandoned_seen, Ordering::Relaxed);
                crate::channel::video_trouble(trouble_fp.as_deref());
                counters.abandoned_seen = gone;
            }
            let peer = trouble_fp.as_deref();
            return Ok(send_counted(msgs, client, peer, f, hx_started, |b| {
                m.send(true, b)
            }));
        }
        Path::Squic(s) => {
            let peer = trouble_fp.as_deref();
            return Ok(send_counted(msgs, client, peer, f, hx_started, |b| {
                s.send(true, b)
            }));
        }
        Path::Inline => {
            // (Sound that waits for the connection goes first: a picture's write keeps it
            // for as long as the network takes.)
            side.sound_first();
            let mut s = w.lock_ok();
            for m in &msgs {
                s.write_all(m)?;
            }
        }
        Path::Quic { tx, .. } => {
            // One item per picture: a receiver that is behind loses whole pictures, never
            // parts of one; each loss is counted (§E.5 `v_skipped`).
            let hx_key = f.hx_video.as_ref().map(|h| h.1);
            let goes = tx.send(QuicFrame {
                msgs,
                hx_key,
                regions_whole,
            });
            if !goes {
                picture_lost(client, f, hx_started);
                return Ok(false);
            }
        }
        // (Nothing made for it: the multicast stream carries the picture.)
        Path::Multicast => {}
        Path::Tcp {
            video: (conns, seq),
        } => {
            for m in &msgs {
                if let Err(e) = tcp::write_striped(conns, m, seq) {
                    counters.fault = Some(e);
                    picture_lost(client, f, hx_started);
                    return Ok(false);
                }
            }
        }
        Path::Udp {
            sock,
            video: (to, id),
            form,
        } => {
            for m in &msgs {
                // A transient error (ENOBUFS under load, a moment without a route)
                // loses packets, which FEC or the next frame covers; only an error
                // lasting UDP_FAILING is the path's.
                match counters.udp_packets.send_message(
                    sock,
                    *to,
                    m,
                    *id,
                    &mut counters.vseq,
                    *form,
                ) {
                    Ok(()) => counters.udp_failing_since = None,
                    Err(e) => {
                        let since = *counters.udp_failing_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= UDP_FAILING {
                            counters.fault = Some(e);
                            picture_lost(client, f, hx_started);
                            return Ok(false);
                        }
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Picture `f`'s messages handed to `send` (false: not taken, the receiver is behind). A
/// receiver that is behind skips frames (§E.5 `v_skipped`): a skipped picture is counted
/// and reported as trouble with this receiver (§E.12.5), and compressed video starts again on
/// a keyframe. (A receiver finds the gap itself, but only by a later picture, which is thrown
/// away for it: where a source sends one only now and then, the next change didn't show.)
/// Gives whether the picture got through.
pub(super) fn send_counted(
    msgs: Vec<Vec<u8>>,
    client: &ClientShared,
    trouble_fp: Option<&str>,
    f: &MediaFrame,
    hx_started: &mut bool,
    mut send: impl FnMut(Vec<u8>) -> bool,
) -> bool {
    let mut skipped = false;
    for m in msgs {
        skipped |= !send(m);
    }
    if skipped {
        picture_lost(client, f, hx_started);
        crate::channel::video_trouble(trouble_fp);
    }
    !skipped
}

/// This receiver's video from the output's shared encoder (§E.18.2) or as SpeedHQ, chosen
/// on frames with a picture; keyframe requests passed on to the encoder (§7.1.4).
pub(super) struct Coding {
    /// The shared encoder its video comes from (§E.18.3).
    pub(super) coded: Option<(Arc<EncSlot>, EncKey)>,
    /// When it moved there (for the pictures still queued from before).
    pub(super) since: Instant,
    pub(super) keyframes_seen: usize,
    /// `q_change_slow` sent (§7.1.2): at identify for an HX source.
    pub(super) told_hx: bool,
    /// The source's picture size, as last seen: not from an encoder that scales (its
    /// pictures are its own size, and would take the receiver off it).
    pub(super) source: (usize, usize),
}

/// The encoder (or none) for this receiver now: not on multicast nor with per-frame streams
/// (§E.18.3), nor for one on this machine that can take the rings (§E.26).
pub(super) fn choose_codec(
    cx: &Ctx,
    wn: &Wants,
    f: &MediaFrame,
    path: &Option<Path>,
    ring_candidate: bool,
    coding: &mut Coding,
    hx_started: &mut bool,
) {
    let Ctx {
        cfg,
        client,
        cache,
        w,
        peer,
        frames,
        link_conn,
        keyframe_requests,
        ..
    } = *cx;
    // (A candidate drops an encoder it had, e.g. from a smaller size asked for before.)
    if let Some(hub) = cache.codec.get().filter(|_| f.width > 0 && f.height > 0) {
        let per_frame = link_conn.is_some() && cfg.frame_streams && wn.frames;
        // A size asked for that doesn't make the source's picture smaller is the full
        // picture's encoder: a display asking for its screen's size shares it with those
        // asking nothing (two 4K screens and a 1080p one on a 1080p source: one encode).
        // Judged on the source's size: a picture from this receiver's smaller encoder is
        // its own size, which took it off that encoder and back on the next picture.
        let scaling = coding
            .coded
            .as_ref()
            .is_some_and(|c| c.1.size.is_some() || c.1.low);
        if f.hx_video.is_none() || !scaling {
            coding.source = (f.width, f.height);
        }
        let key_size = wn
            .size
            .filter(|_| fit_size(coding.source, wn) != coding.source);
        let want = (!matches!(path, Some(Path::Multicast)) && !per_frame && !ring_candidate)
            .then(|| {
                // NDI receivers: NDI|HX when the output (else the machine) says so.
                if wn.codecs.is_empty() && client.plain_ndi.load(Ordering::Relaxed) {
                    let ndi = hub.out.ndi.or(crate::node::video::machine().ndi);
                    return crate::codec::choose_ndi(
                        ndi.unwrap_or(crate::codec::NdiVideo::SpeedHq),
                        &hub.offered,
                        client.hevc_ok.load(Ordering::Relaxed),
                    );
                }
                // An encoder already running for another receiver, rather than a
                // second encode or SpeedHQ (§E.18.9); not for an input that only allows
                // compressed video when the output offers it only to those that prefer it.
                // (Only where the machine has a hardware encoder: a hub there only for the
                // CPU's, for receivers that take compressed video only, changes nothing
                // for the others.)
                let only = wn.codec_use.as_deref() == Some("only");
                let gpu = !hub.offered.is_empty();
                let joins = match wn.codec_use.as_deref() {
                    Some("prefer") => gpu,
                    Some("allow") => gpu && hub.out.policy != crate::codec::CodecPolicy::Offer,
                    _ => false,
                };
                // The source's own compressed pictures in a codec it decodes, at their
                // size: passed through, rather than its first choice encoded (a 4K
                // HEVC file was decoded and encoded again as H.264 for receivers on
                // default settings). Not at a lower picture rate: the source's stream
                // can't drop pictures.
                let (w, h) = target_size(f, wn);
                if let Some(c) = hub.passing().filter(|c| {
                    (joins || only)
                        && wn.codecs.contains(c)
                        && hub.passes_to(wn)
                        && (w, h) == (f.width, f.height)
                        && wn.every.is_none()
                }) {
                    return Some(c);
                }
                if let Some(c) = joins
                    .then(|| {
                        let current = coding.coded.as_ref().map(|c| c.1.codec);
                        let running =
                            hub.running(key_size, wn.low, wn.every, |c| hub.depth_for(wn, c));
                        crate::codec::join_running(&wn.codecs, &running, current)
                    })
                    .flatten()
                {
                    return Some(c);
                }
                crate::codec::choose_cpu(
                    &hub.offered,
                    &hub.cpu,
                    &wn.codecs,
                    wn.codec_use.as_deref(),
                )
                .or_else(|| {
                    crate::codec::choose(
                        &hub.out,
                        &hub.offered,
                        &wn.codecs,
                        wn.codec_use.as_deref(),
                        w * h,
                    )
                })
            })
            .flatten()
            .map(|codec| EncKey {
                codec,
                size: key_size,
                low: wn.low,
                every: wn.every,
                only: wn.codec_use.as_deref() == Some("only"),
                depth: hub.depth_for(wn, codec),
            });
        if coding.coded.as_ref().map(|c| c.1) != want {
            if let Some((slot, _)) = coding.coded.take() {
                hub.unsubscribe(&slot, &frames.0);
            }
            if let Some(k) = want {
                // An NDI receiver is told it is getting HX (§7.1.2), once.
                if wn.codecs.is_empty() && !std::mem::replace(&mut coding.told_hx, true) {
                    let _ = send_text(
                        w,
                        kind::METADATA,
                        r#"<ndi_capabilities q_change_slow="true"/>"#,
                    );
                }
                coding.coded = hub.subscribe(k, frames.0.clone()).map(|s| (s, k));
                // Said once it has its encoder: with none (no thread), this is tried again
                // on every picture (the line came with each).
                if coding.coded.is_some() {
                    crate::log::log(&format!("receiver {peer}: {} video", k.codec.name()));
                }
                coding.since = Instant::now();
                *hx_started = false;
            }
            client
                .coded
                .store(coding.coded.is_some(), Ordering::Relaxed);
            *client.slot.lock_ok() = coding.coded.as_ref().map(|c| c.0.clone());
        }
        // Keyframe requests reach the shared encoder (§7.1.4).
        let asked = keyframe_requests.load(Ordering::Relaxed);
        if asked != coding.keyframes_seen {
            coding.keyframes_seen = asked;
            if let Some((slot, _)) = &coding.coded {
                slot.keyframe.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Whether [`open_media`] may have to wait for the receiver: a handshake, probes, connections.
/// The other paths (the link's streams, multicast, the control connection) are there at once.
pub(super) fn opening_waits(cx: &Ctx, wn: &Wants) -> bool {
    if cx.link_conn.is_some() {
        return false;
    }
    if cx.secure {
        return wn.squic.is_some();
    }
    let plain = |a: &Arc<McOffer>| a.mode != crate::mcast::Mode::Encrypted;
    let multicast = wn.multicast && cx.multicast_announcement.as_ref().is_some_and(plain);
    !multicast && (wn.quic.is_some() || wn.udp.is_some() || wn.tcp.is_some())
}

/// The receiver's media path as the transports it asks for have it: the link's streams or
/// multicast (§E.11.5), secure QUIC or media inline (§E.8.4), or QUIC, UDP, TCP or multicast
/// (§6). Gives the pictures' half and the sound's. (Off the multicast stream the receiver is
/// taken by the caller, once this path is open.)
pub(super) fn open_media(
    cx: &Ctx,
    wn: &Wants,
    mc_member: &mut Option<crate::mcast::Member>,
    mc_keys_sent: &mut u64,
    set_mc: &mut dyn FnMut(Option<bool>),
) -> io::Result<(Path, SoundWay)> {
    let Ctx {
        cfg,
        client,
        w,
        peer,
        link_conn,
        multicast_announcement,
        session_creds,
        secure,
        ..
    } = *cx;
    // Pictures refused while connecting are expected, not "skipped" (§E.5). (Sound is kept
    // meanwhile, and counts nowhere.)
    let skipped = client.skipped.load(Ordering::Relaxed);
    let forget_refused = || client.skipped.store(skipped, Ordering::Relaxed);
    if let Some(lc) = link_conn {
        // The link's media streams, or multicast if the receiver asked for it and
        // this output sends it (§E.11.5).
        // Per-receiver mode keeps IDN receivers on the link; encrypted mode needs a
        // receiver that takes it (§E.17.1), in the packets it is sent in (§E.33): one
        // stream for all of them.
        let ann = multicast_announcement.as_ref().filter(|a| match a.mode {
            crate::mcast::Mode::Plain => true,
            crate::mcast::Mode::Encrypted => wn.mc_encrypted && wn.udp_short,
            crate::mcast::Mode::PerReceiver => false,
        });
        return Ok(match (ann, wn.multicast) {
            (Some(ann), true) => {
                // The keys first, then where to find the stream (§E.17.2).
                if let Some(g) = &ann.group {
                    for m in g.key_messages() {
                        send_text(w, kind::CONTROL, &m)?;
                    }
                    *mc_keys_sent = g.version();
                    *mc_member = Some(g.join());
                }
                send_text(w, kind::CONTROL, &ann.xml)?;
                set_mc(Some(wn.low));
                (Path::Multicast, SoundWay::Multicast)
            }
            _ => {
                // One stream per frame when both sides want it (§E.13.1).
                let per_frame = cfg.frame_streams && wn.frames;
                if per_frame {
                    crate::log::log(&format!("receiver {peer}: one stream per video frame"));
                }
                let media = Arc::new(lc.media(per_frame));
                (Path::Link(media.clone()), SoundWay::Link(media))
            }
        });
    }
    if secure {
        // secure/1 (§E.8.4): secure QUIC if the receiver offers it and it answers in
        // time, else media inline on the control connection, which is inside TLS.
        // Never unencrypted; a QUIC failure other than silence ends the session.
        let Some(offer) = &wn.squic else {
            return Ok((Path::Inline, SoundWay::Control));
        };
        let key = session_creds
            .as_ref()
            .expect("an encrypted session has credentials");
        let r = crate::squic::connect(key, peer.ip(), offer, crate::squic::CONNECT_TIMEOUT);
        forget_refused();
        return match r {
            Ok(s) => {
                crate::log::log(&format!(
                    "receiver {peer}: media over secure QUIC (UDP {})",
                    offer.port
                ));
                let s = Arc::new(s);
                Ok((Path::Squic(s.clone()), SoundWay::Squic(s)))
            }
            Err(crate::squic::ConnectError::Unreachable(e)) => {
                crate::log::log(&format!(
                    "receiver {peer}: encrypted media on the control connection: UDP {} blocked? ({e})",
                    offer.port
                ));
                Ok((Path::Inline, SoundWay::Control))
            }
            Err(e) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                e.to_string(),
            )),
        };
    }
    // Encrypted mode sends no plain copy: others get unicast (§E.17.1).
    let ann = multicast_announcement
        .as_ref()
        .filter(|a| a.mode != crate::mcast::Mode::Encrypted);
    match (ann, wn.multicast) {
        // Multicast is preferred when both sides allow it (§6.1).
        (Some(ann), true) => {
            send_text(w, kind::CONTROL, &ann.xml)?;
            set_mc(Some(wn.low));
            Ok((Path::Multicast, SoundWay::Multicast))
        }
        _ => {
            let path = open_path(peer.ip(), wn, client)?;
            forget_refused();
            Ok(path)
        }
    }
}
