//! The receiver's work: its core's handling, the network loop, multicast, the desk's
//! push channel.

use super::*;

/// Whether session `s` is refused for its token (none given, refused: withdrawn or
/// expired, or not allowed to listen): this phone may not play the flow.
fn not_listening(s: &Session) -> bool {
    matches!(
        s,
        Session::Refused(Error::TokenNeeded(_) | Error::TokenRefused(_) | Error::NotAllowed(_))
    )
}

impl Core {
    pub(super) fn event(&self, e: Event) {
        // The callback, counted in flight until it returns (or panics): replacing it
        // waits for that (`set_event_callback`).
        let cb = {
            let mut sink = self.callback.lock_ok();
            let set = sink.set;
            let f = sink.f.clone();
            if f.is_some() {
                *sink.in_flight.entry(set).or_default() += 1;
            }
            f.map(|f| (f, set))
        };
        if let Some((cb, set)) = cb {
            struct Done<'a>(&'a Core, u64);
            impl Drop for Done<'_> {
                fn drop(&mut self) {
                    IN_CALLBACK.with(|d| d.set(d.get() - 1));
                    let mut sink = self.0.callback.lock_ok();
                    if let Some(n) = sink.in_flight.get_mut(&self.1) {
                        *n -= 1;
                        if *n == 0 {
                            sink.in_flight.remove(&self.1);
                        }
                    }
                    drop(sink);
                    self.0.callback_cv.notify_all();
                }
            }
            IN_CALLBACK.with(|d| d.set(d.get() + 1));
            let _done = Done(self, set);
            cb(&e);
            return;
        }
        let mut q = self.events.lock_ok();
        if q.len() >= 256 {
            q.pop_front();
        }
        q.push_back(e);
        self.events_cv.notify_all();
    }

    pub(super) fn shut(&self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let mcast = {
            let mut n = self.net.lock_ok();
            if let Some(to) = n.desk_udp {
                n.sent += 1;
                let bye = Packet::Bye {
                    flow: n.flow,
                    client: self.client,
                    count: n.sent,
                };
                let _ = self.socket.send_to(&bye.sealed(&n.key), to);
            }
            n.mcast.take()
        };
        if let Some((stop, t)) = mcast {
            stop.store(true, Ordering::Relaxed);
            join_unless_current(t);
        }
        self.forget_sound();
        self.net_cv.notify_all();
        self.events_cv.notify_all();
    }

    /// What waits to be played is let go: the flow ended, or this phone may not play it.
    fn forget_sound(&self) {
        self.timed.input.lock_ok().begin_again();
    }

    /// The gains for the audio thread, from the mix and channels now.
    pub(super) fn recompile(&self, c: &Ctl) {
        let compiled = mixing::compile(c.mix.as_ref(), &c.channels);
        let mut slot = self.compiled.lock_ok();
        if *slot != compiled {
            // Its decoders made here, before the audio thread is told.
            self.timed.input.lock_ok().offer(&compiled);
            *slot = compiled;
        }
    }

    /// A change of this phone's: heard at once, sent to the desk.
    /// `f` changes the mix (`ch` given: that channel's entry, by its pair's lead).
    pub(super) fn edit(
        &self,
        ch: Option<u16>,
        field: &str,
        f: impl FnOnce(&mut Mix, Option<u16>),
    ) -> Result<(), Error> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let mut c = self.ctl.lock_ok();
        let lead = ch.map(|ch| c.lead(ch)).transpose()?;
        let Some(m) = c.mix.as_mut() else {
            return Err(Error::NoMix(
                "not known yet (no state from the desk)".into(),
            ));
        };
        f(m, lead);
        let key = match lead {
            Some(id) => format!("c{id}.{field}"),
            None => field.to_owned(),
        };
        c.pending.entry(key).or_default().dirty = true;
        self.recompile(&c);
        Ok(())
    }

    /// A packet in from the desk's address (or, `mcast`, on the group's port): taken only
    /// with the tag of its key, the session's or the group's. (An address can be forged:
    /// any host could put its own sound in the ears, or end the session.)
    pub(super) fn packet(&self, b: &[u8], mcast: bool) {
        let key = {
            let n = self.net.lock_ok();
            let k = if mcast { &n.flow_key } else { &n.key };
            k.clone()
        };
        if !key.holds(b) {
            if !mcast {
                self.untagged(b);
            }
            return;
        }
        match wire::parse(b) {
            Some(Packet::Audio(a)) => self.audio(a, mcast),
            Some(Packet::Reply(r)) if !mcast && self.newer(&r) => self.reply(r),
            _ => {}
        }
    }

    /// A desk that started again has no key of this phone's to tag its "no such session"
    /// with. Nobody vouches for it, so it ends nothing here: the desk's API is asked, now
    /// and then at most.
    fn untagged(&self, b: &[u8]) {
        let Some(Packet::Reply(r)) = wire::parse(b) else {
            return;
        };
        if r.status != Reply::Unknown || r.client != self.client {
            return;
        }
        let now = Instant::now();
        let mut n = self.net.lock_ok();
        if n.hinted
            .is_none_or(|t| now.duration_since(t) >= UNTAGGED_EVERY)
        {
            n.hinted = Some(now);
            self.refetch.store(true, Ordering::Relaxed);
        }
    }

    /// Whether REPLY `r` is newer than those before it (not one sent again); the frames'
    /// number taken from it.
    fn newer(&self, r: &wire::Reply) -> bool {
        let mut n = self.net.lock_ok();
        if r.client != self.client || r.count <= n.heard {
            return false;
        }
        n.heard = r.count;
        if n.seq.is_none_or(|s| ahead(r.seq, s) > 0) {
            n.seq = Some(r.seq);
        }
        true
    }

    /// The desk's API refused this phone's token as it was shown again, by `e`: refused as
    /// the desk's REPLY would (a session it still answers goes on, unless it is to change
    /// to a new token).
    pub(super) fn not_joined(&self, e: &Error) {
        let refused = Session::Refused(e.clone());
        let mut n = self.net.lock_ok();
        if !not_listening(&refused) || (n.session == Session::Ok && !n.rejoin) {
            return;
        }
        n.session = refused;
        n.keepalive_sent = None;
        n.next_subscribe = Instant::now() + Duration::from_secs(3);
        self.forget_sound();
        drop(n);
        self.net_cv.notify_all();
    }

    /// An AUDIO packet in, its tag checked.
    pub(super) fn audio(&self, a: wire::Audio, mcast: bool) {
        // (The site's time first: this thread set aside between the two makes a frame look
        // taken later than it was, which the fit passes over, and never earlier.)
        let site = if a.flags & wire::TIME_SITE != 0 {
            let clock = self.site_clock.lock_ok().clone();
            clock.and_then(|now| now())
        } else {
            None
        };
        let came = self.steady_ns();
        let taken = site.map(|now| came - (now - i128::from(a.time)));
        {
            let mut n = self.net.lock_ok();
            // (Nor while its token is refused: the desk no longer sends to it, and a
            // multicast copy still sent for other phones isn't this one's to play.)
            if a.flow != n.flow || not_listening(&n.session) {
                return;
            }
            // (An old packet sent again: dropped here. One of seconds ago looked like the
            // flow started again, and emptied the buffer.)
            let Some(off) = n.seq.map(|s| ahead(a.seq, s)) else {
                return;
            };
            if !(-FRAMES_BEHIND..=FRAMES_AHEAD).contains(&off) {
                return;
            }
            if off > 0 {
                n.seq = Some(a.seq);
            }
            if a.layout != n.layout {
                self.refetch.store(true, Ordering::Relaxed);
            }
            let now = Instant::now();
            n.audio_at = Some(now);
            if mcast {
                n.mcast_audio_at = Some(now);
            }
        }
        self.timed.input.lock_ok().arrived(&a, came, taken);
    }

    pub(super) fn reply(&self, r: wire::Reply) {
        if r.client != self.client {
            return;
        }
        let mut events = Vec::new();
        {
            let mut n = self.net.lock_ok();
            let now = Instant::now();
            n.last_reply = Some(now);
            if r.keepalive_ms > 0 {
                n.keepalive = Duration::from_millis(u64::from(r.keepalive_ms.clamp(100, 10_000)));
            }
            if r.timeout_ms > 0 {
                n.timeout = Duration::from_millis(u64::from(r.timeout_ms.max(500)));
            }
            match r.status {
                Reply::Ok => {
                    // A REPLY names no request. While the session is being made, an OK
                    // completes it only as the answer to a SUBSCRIBE sent since the last
                    // change (new flags, a new token); one while a KEEPALIVE from before
                    // is unanswered is taken as that one's (replies come in order), and
                    // the SUBSCRIBE goes again.
                    let keepalive_due = n.keepalive_sent.is_some();
                    // (No round trip taken while the session is being made: the OK may be
                    // the SUBSCRIBE's, the KEEPALIVE's lost, and timed from the KEEPALIVE
                    // it was far too long.)
                    if let Some(t) = n.keepalive_sent.take()
                        && n.session == Session::Ok
                    {
                        let trip = t.elapsed();
                        // (As measured: the frames' lateness is held against it.)
                        let trip_ns = i64::try_from(trip.as_nanos()).unwrap_or(i64::MAX);
                        let now = self.steady_ns();
                        self.timed.input.lock_ok().round_trip(Some(trip_ns), now);
                        let ms = trip.as_secs_f32() * 1000.0;
                        n.rtt_ms = Some(n.rtt_ms.map_or(ms, |r| r + (ms - r) * 0.2));
                    }
                    if n.session != Session::Ok && n.subscribe_sent && !keepalive_due {
                        n.subscribe_sent = false;
                        n.session = Session::Ok;
                        n.subscribed_at.get_or_insert(now);
                        n.error = None;
                        events.push(Event::Connected {
                            transport: n.transport,
                        });
                    }
                    if r.flow != n.flow && r.flow != 0 {
                        // The desk started again: its new flow, described afresh.
                        n.flow = r.flow;
                        self.forget_sound();
                        self.refetch.store(true, Ordering::Relaxed);
                    }
                    if r.layout != n.layout {
                        self.refetch.store(true, Ordering::Relaxed);
                    }
                }
                Reply::Unknown => {
                    // (A KEEPALIVE's answer: none is due now.)
                    n.keepalive_sent = None;
                    // (Another session: its way here is measured anew.)
                    let input = &self.timed.input;
                    input.lock_ok().round_trip(None, self.steady_ns());
                    n.session = Session::Connecting;
                    n.next_subscribe = n.next_subscribe.min(now + Duration::from_millis(100));
                    events.push(Event::Disconnected {
                        reason: "the desk had no session (it started again, or ours timed out)"
                            .into(),
                    });
                }
                Reply::Busy => {
                    n.next_subscribe = now + Duration::from_secs(1);
                    if n.session != Session::Ok {
                        n.session = Session::Refused(Error::Busy(r.message.clone()));
                    }
                }
                s => {
                    let e = Error::of_reply(s, &r.message);
                    n.error = Some(e.to_string());
                    if n.session != Session::Refused(e.clone()) {
                        events.push(Event::Error(e.clone()));
                    }
                    let full = matches!(e, Error::Full(_));
                    n.session = Session::Refused(e);
                    n.next_subscribe = now + Duration::from_secs(3);
                    // Refused for its token, during the session too (withdrawn or expired:
                    // told by the desk at once, or as a KEEPALIVE's answer): no KEEPALIVE's
                    // answer is waited for, and what the buffer holds isn't played (nor
                    // anything after, until the desk takes the session again).
                    if not_listening(&n.session) {
                        n.keepalive_sent = None;
                        self.forget_sound();
                    }
                    // Auto, fallen back to unicast for want of multicast audio, and the
                    // desk has no room for another unicast phone: back to the group, whose
                    // audio may be back (it stayed refused, out of the
                    // group, for good). Asked at the refusal's pace; its audio waited for
                    // afresh, and with none unicast is tried again.
                    if full
                        && n.asked == Transport::Auto
                        && n.transport == Transport::Unicast
                        && n.mcast_gap
                        && n.group.is_some()
                    {
                        n.transport = Transport::Multicast;
                        n.mcast_gap = false;
                        n.mcast_audio_at = None;
                        n.subscribe_sent = false;
                        events.push(Event::TransportChanged {
                            transport: Transport::Multicast,
                            reason: "the desk has no room for another unicast phone".into(),
                        });
                    }
                }
            }
        }
        self.net_cv.notify_all();
        for e in events {
            self.event(e);
        }
    }

    /// Waits until the desk takes the session, at most until `end` (`None`: for good). A
    /// refusal ends the wait, but for a busy desk, which is asked again until `end`; the
    /// wait then ends with what it said, not as if no answer had come.
    pub(super) fn answered(&self, end: Option<Instant>) -> Result<(), Error> {
        let mut busy = None;
        let mut n = self.net.lock_ok();
        loop {
            match &n.session {
                Session::Ok => return Ok(()),
                Session::Refused(e @ Error::Busy(_)) => busy = Some(e.clone()),
                Session::Refused(e) => return Err(e.clone()),
                Session::Connecting => {}
            }
            let left = time_left(end);
            if left.is_zero() {
                return Err(busy.unwrap_or(Error::Timeout));
            }
            n = self
                .net_cv
                .wait_timeout(n, left)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// The session's timers: subscribe (and again), keepalives, multicast's fallback.
    pub(super) fn tick(&self) {
        let now = Instant::now();
        let mut events = Vec::new();
        let mut n = self.net.lock_ok();
        if n.session == Session::Ok
            && n.last_reply
                .is_some_and(|t| now.duration_since(t) > n.timeout)
        {
            n.session = Session::Connecting;
            n.next_subscribe = now;
            // Its KEEPALIVEs went unanswered: no answer to them is waited for (the
            // SUBSCRIBE's OK is the desk's when it is back).
            n.keepalive_sent = None;
            events.push(Event::Disconnected {
                reason: "the desk stopped answering".into(),
            });
        }
        // Multicast that doesn't come (or stopped): unicast, when the phone left it to us.
        if n.asked == Transport::Auto
            && n.transport == Transport::Multicast
            && n.session == Session::Ok
        {
            let wait = self.cfg.multicast_wait;
            let since = n.subscribed_at.unwrap_or(now);
            let why = match n.mcast_audio_at {
                None if now.duration_since(since) > wait => {
                    Some(format!("no multicast audio within {} ms", wait.as_millis()))
                }
                Some(t) if now.duration_since(t) > wait.max(Duration::from_secs(1)) => {
                    Some("multicast audio stopped".to_owned())
                }
                _ => None,
            };
            if let Some(reason) = why {
                n.transport = Transport::Unicast;
                n.mcast_gap = true;
                n.session = Session::Connecting;
                n.next_subscribe = now;
                events.push(Event::TransportChanged {
                    transport: Transport::Unicast,
                    reason,
                });
            }
        }
        // Asked for multicast only: a group nothing comes from is joined again (a network card
        // that went away and came back is in none).
        if n.asked == Transport::Multicast
            && n.transport == Transport::Multicast
            && n.session == Session::Ok
            && n.mcast_audio_at
                .or(n.subscribed_at)
                .is_some_and(|t| now.duration_since(t) > GROUP_SILENT)
            && let Some((stop, _)) = &n.mcast
        {
            // (Its thread ends, and the packets' thread starts another.)
            stop.store(true, Ordering::Relaxed);
            n.mcast_audio_at = None;
            n.subscribed_at = Some(now);
        }
        // The group: joined while multicast, left otherwise.
        let want_group = (n.transport == Transport::Multicast)
            .then_some(n.group)
            .flatten();
        if want_group.is_none()
            && let Some((stop, t)) = n.mcast.take()
        {
            stop.store(true, Ordering::Relaxed);
            drop(n);
            let _ = t.join();
            n = self.net.lock_ok();
        }
        let subscribe = n.session != Session::Ok && now >= n.next_subscribe && !n.rejoin;
        let renew = n.session == Session::Ok && now.duration_since(n.last_keepalive) >= n.keepalive;
        let Some(to) = n.desk_udp else {
            return;
        };
        if subscribe {
            n.next_subscribe = now + Duration::from_millis(500);
            n.subscribes += 1;
            n.subscribe_sent = true;
            let flags = match n.transport {
                Transport::Multicast => wire::WANT_MULTICAST,
                _ => wire::WANT_UNICAST,
            };
            if n.transport == Transport::Multicast {
                // (Its audio is waited for afresh: that heard before a gap says nothing of
                // the group now, and would look as if it had just stopped.)
                n.subscribed_at = None;
                n.mcast_audio_at = None;
            }
            n.sent += 1;
            let p = Packet::Subscribe(wire::Subscribe {
                flow: n.flow,
                client: self.client,
                flags,
                count: n.sent,
            });
            let _ = self.socket.send_to(&p.sealed(&n.key), to);
        } else if renew {
            n.last_keepalive = now;
            n.keepalive_sent = Some(now);
            n.sent += 1;
            let p = Packet::Keepalive {
                flow: n.flow,
                client: self.client,
                count: n.sent,
            };
            let _ = self.socket.send_to(&p.sealed(&n.key), to);
        }
        drop(n);
        for e in events {
            self.event(e);
        }
    }

    /// The description fetched again (a new flow or layout): its channels, ports, group.
    pub(super) fn refresh(&self) -> Result<(), Error> {
        let token = self.token.lock_ok().clone();
        let end = Instant::now() + http::REQUEST_WITHIN;
        let d = fetch_description(&self.endpoint, self.client, &token, end)?;
        self.described(d);
        // (Unless a newer one was given meanwhile.)
        if *self.token.lock_ok() == token {
            self.net.lock_ok().rejoin = false;
        }
        Ok(())
    }

    /// Description `d` taken over. A desk started again (another flow), or another group,
    /// is a fresh start for multicast: a phone not asked to stay on unicast goes to the
    /// group as one that just connected does, whatever came of the group before. (It had
    /// gone to unicast while the desk was away, and stayed there for good.)
    pub(super) fn described(&self, d: Description) {
        // (Against the last description, not `Net::flow`: a REPLY may have set that.)
        let anew = {
            let last = self.desc.lock_ok();
            last.flow != d.flow || last.multicast != d.multicast
        };
        let mut back = false;
        let mut ended = false;
        {
            let mut n = self.net.lock_ok();
            let now = Instant::now();
            n.flow_key = d.flow_key.clone();
            if n.key != d.key {
                // The desk had no session of this phone's: a new one, under its new key.
                n.key = d.key.clone();
                n.heard = 0;
                n.seq = None;
                n.keepalive_sent = None;
                n.subscribe_sent = false;
                ended = n.session == Session::Ok;
                n.session = Session::Connecting;
                n.next_subscribe = now;
            }
            let other_flow = d.flow != n.flow;
            if other_flow {
                n.flow = d.flow;
                self.forget_sound();
            }
            n.layout = d.layout;
            if let Some(p) = self.cfg.udp_port.or(d.unicast) {
                n.desk_udp = Some(SocketAddr::new(self.endpoint.addr.ip(), p));
            }
            if n.group != d.multicast {
                n.group = d.multicast;
                if let Some((stop, _)) = &n.mcast {
                    // (Joined again, on the new group, at the next tick.)
                    stop.store(true, Ordering::Relaxed);
                }
            }
            if n.group.is_none() && n.transport == Transport::Multicast {
                n.transport = Transport::Unicast;
                n.mcast_gap = false;
                n.session = Session::Connecting;
                n.subscribe_sent = false;
            } else if anew && n.group.is_some() && n.asked != Transport::Unicast {
                back = n.transport != Transport::Multicast;
                n.transport = Transport::Multicast;
                n.mcast_gap = false;
                // Its audio waited for from now: none could come before the group was known.
                n.mcast_audio_at = None;
                n.subscribed_at = Some(now);
                // Subscribed again when the desk has it as a unicast phone, or not at all
                // (the session is from before the desk started again). A refused session
                // is asked again at its own pace.
                if (back || other_flow) && n.session == Session::Ok {
                    n.session = Session::Connecting;
                    n.next_subscribe = now;
                }
                if back {
                    n.subscribe_sent = false;
                }
            }
        }
        if ended {
            self.event(Event::Disconnected {
                reason: "the desk had no session (it started again, or ours timed out)".into(),
            });
        }
        if back {
            self.event(Event::TransportChanged {
                transport: Transport::Multicast,
                reason: "the desk started again, or has another group".into(),
            });
        }
        self.set_channels(d.channels.clone());
        *self.desc.lock_ok() = d;
    }

    pub(super) fn set_channels(&self, list: Vec<Channel>) {
        let mut c = self.ctl.lock_ok();
        if c.channels == list {
            return;
        }
        c.channels = list;
        self.recompile(&c);
        drop(c);
        self.event(Event::ChannelsChanged);
    }

    /// The desk's state from the push channel: an `iem:` token's (`channels`, `layout`,
    /// `mixes`, `error`), or the whole desk's (`iem.channels`, `iem.mixes`).
    pub(super) fn apply_state(&self, st: &Value) {
        let (chans, layout, offered, token, err) = if st.get("mix").is_some() {
            let offered = match st["mixes"].as_array() {
                Some(l) => l.clone(),
                None => st["mix"]
                    .is_object()
                    .then(|| st["mix"].clone())
                    .into_iter()
                    .collect(),
            };
            (
                &st["channels"],
                &st["layout"],
                offered,
                true,
                st["error"].as_str(),
            )
        } else if st["iem"].is_object() {
            let offered = st["iem"]["mixes"].as_array().cloned().unwrap_or_default();
            (
                &st["iem"]["channels"],
                &st["iem"]["layout"],
                offered,
                false,
                None,
            )
        } else {
            return;
        };
        if let Some(l) = layout.as_u64().map(|l| l as u16) {
            if self.net.lock_ok().layout != l {
                self.refetch.store(true, Ordering::Relaxed);
            }
            if chans.is_array() {
                self.set_channels(mixing::channels_of(chans));
            }
        }
        let mut c = self.ctl.lock_ok();
        c.offered = offered;
        c.token_mixes = token;
        self.follow(c, err);
    }

    /// The mix named (`Ctl::mix_id`) taken from the mixes offered last: for a token of
    /// mixes, its first when none is named. None: a `no_mix` error, once, and silence.
    pub(super) fn follow<'a>(&'a self, mut c: MutexGuard<'a, Ctl>, err: Option<&str>) {
        let found = match &c.mix_id {
            Some(w) => c.offered.iter().find(|m| m["id"] == w.as_str()),
            None if c.token_mixes => c.offered.first(),
            None => None,
        };
        let Some(desk) = found.and_then(Mix::from_json) else {
            if !c.no_mix_said {
                c.no_mix_said = true;
                let why = match (&c.mix_id, err) {
                    (_, Some(e)) => e.to_owned(),
                    (Some(m), None) if c.token_mixes => {
                        format!("IEM mix {m:?} is not one of this token's on this desk")
                    }
                    (Some(m), None) => format!("no IEM mix {m:?} on this desk"),
                    (None, None) => "name a mix (Config::mix): this token is not for one".into(),
                };
                drop(c);
                self.event(Event::Error(Error::NoMix(why)));
                c = self.ctl.lock_ok();
            }
            if c.mix.is_some() {
                c.mix = None;
                c.desk_mix = None;
                self.recompile(&c);
            }
            return;
        };
        c.no_mix_said = false;
        if c.mix_id.is_none() {
            c.mix_id = Some(desk.id.clone());
        }
        c.desk_mix = Some(desk);
        let merged = c.merged();
        if merged != c.mix {
            let first = c.mix.is_none();
            c.mix = merged;
            self.recompile(&c);
            drop(c);
            if !first {
                self.event(Event::MixChanged);
            }
        }
    }

    /// The desk's `iem_meters` (idn-iem.md §I.7.1), kept while asked for.
    pub(super) fn apply_meters(&self, v: &Value) {
        let Some((seq, channels)) = Meters::parse_desk(v) else {
            return;
        };
        // (Looked at under the lock: one turned off meanwhile stays empty.)
        let mut d = self.desk_meters.lock_ok();
        if self.meters_on.load(Ordering::SeqCst) {
            *d = DeskMeters {
                seq,
                channels,
                received: Some(Instant::now()),
                refused: None,
            };
        }
    }

    /// The desk's reply to a subscription (the meters'): a refusal kept, said in
    /// [`Meters::refused`].
    pub(super) fn subscribe_reply(&self, v: &Value) {
        let mut d = self.desk_meters.lock_ok();
        if self.meters_on.load(Ordering::SeqCst) {
            d.subscribe_reply(v);
        }
    }

    /// A command's reply: its control confirmed (or refused: the desk's value back).
    pub(super) fn ack(&self, v: &Value) {
        let Some(id) = v["id"].as_u64() else { return };
        let ok = v["ok"].as_bool().unwrap_or(false);
        let mut c = self.ctl.lock_ok();
        let Some(key) = c
            .pending
            .iter()
            .find(|(_, p)| p.inflight == Some(id))
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        let dirty = c.pending.get_mut(&key).is_some_and(|p| {
            p.inflight = None;
            p.dirty
        });
        if !ok || !dirty {
            c.pending.remove(&key);
        }
        if !ok {
            let merged = c.merged();
            if merged != c.mix {
                c.mix = merged;
                self.recompile(&c);
            }
            drop(c);
            let why = v["error"].as_str().unwrap_or("refused").to_owned();
            self.event(Event::Error(Error::Desk(why)));
        }
    }
}

/// The first wait before a try that failed is made again, and the longest: each is twice
/// the one before.
pub(super) const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(5);

/// When something that failed is tried again.
pub(super) struct Retry {
    pub(super) wait: Duration,
    next: Instant,
}

impl Retry {
    pub(super) fn new() -> Retry {
        Retry {
            wait: RETRY_FIRST,
            next: Instant::now(),
        }
    }

    pub(super) fn due(&self) -> bool {
        Instant::now() >= self.next
    }

    pub(super) fn failed(&mut self) {
        self.next = Instant::now() + self.wait;
        self.wait = (self.wait * 2).min(RETRY_MOST);
    }

    pub(super) fn worked(&mut self) {
        *self = Retry::new();
    }
}

/// How long a group may be silent, with the desk answering, before it is joined again.
const GROUP_SILENT: Duration = Duration::from_secs(5);
/// How often an untagged "no such session" is followed at most.
const UNTAGGED_EVERY: Duration = Duration::from_secs(2);
/// How far a frame's number may be behind the newest known (2 s: as far as the buffer
/// takes it without starting afresh), and before it (20 s: a REPLY says the number every
/// second or so; a count that has gone round makes no packet of months ago new).
const FRAMES_BEHIND: i32 = 400;
const FRAMES_AHEAD: i32 = 4000;

/// How many frames `a` is after `b` (the numbers wrap).
fn ahead(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// How long a receive loop waits after an error that may last.
pub(super) const ERROR_WAIT: Duration = Duration::from_millis(50);

/// After the receive error `e`: waits [`ERROR_WAIT`], unless it passes on its own (the read
/// timeout, an interruption, or what Windows reports for one datagram). The socket broken
/// or the network gone gives the same error at once, again and again: the loop spun, a
/// whole core of the phone's. (Written out here: this crate is without IDN's common one on
/// a phone.)
pub(super) fn wait_after(e: &std::io::Error) {
    if !passes_by_itself(e) {
        std::thread::sleep(ERROR_WAIT);
    }
}

/// Whether the receive error `e` is over with the next try.
pub(super) fn passes_by_itself(e: &std::io::Error) -> bool {
    use std::io::ErrorKind as K;
    /// WSAEMSGSIZE (a datagram larger than the buffer) and WSAENETRESET (one whose way was
    /// too long): one datagram each.
    const ONE_OFF: [i32; 2] = [10040, 10052];
    matches!(
        e.kind(),
        K::WouldBlock | K::TimedOut | K::Interrupted | K::ConnectionReset
    ) || (cfg!(windows) && e.raw_os_error().is_some_and(|c| ONE_OFF.contains(&c)))
}

/// The UDP session's thread: answers, unicast audio, the timers.
pub(super) fn net_loop(core: Arc<Core>) {
    let mut buf = vec![0u8; wire::MAX_PACKET + 1];
    // Joining the group, when it fails; and the failure told (once while it stays so).
    let mut joining = Retry::new();
    let mut join_said: Option<Error> = None;
    while !core.stop.load(Ordering::Relaxed) {
        match core.socket.recv_from(&mut buf) {
            Ok((len, from)) => {
                // (From the desk's address only.)
                let desk = core.net.lock_ok().desk_udp;
                if desk == Some(from) {
                    core.packet(&buf[..len], false);
                }
            }
            Err(e) => wait_after(&e),
        }
        core.tick();
        // The group joined when multicast is wanted.
        let join = {
            let n = core.net.lock_ok();
            let finished = n
                .mcast
                .as_ref()
                .is_some_and(|(s, _)| s.load(Ordering::Relaxed));
            (n.transport == Transport::Multicast && (n.mcast.is_none() || finished))
                .then_some(n.group)
                .flatten()
                .filter(|_| joining.due())
        };
        if let Some(g) = join {
            let old = core.net.lock_ok().mcast.take();
            if let Some((_, t)) = old {
                let _ = t.join();
            }
            match mcast_start(&core, g) {
                Ok(m) => {
                    core.net.lock_ok().mcast = Some(m);
                    joining.worked();
                    join_said = None;
                }
                Err(e) => {
                    let mut n = core.net.lock_ok();
                    n.error = Some(e.to_string());
                    if n.asked == Transport::Auto {
                        n.transport = Transport::Unicast;
                        n.mcast_gap = false;
                        n.session = Session::Connecting;
                        n.subscribe_sent = false;
                        n.next_subscribe = Instant::now();
                        drop(n);
                        core.event(Event::TransportChanged {
                            transport: Transport::Unicast,
                            reason: e.to_string(),
                        });
                    } else {
                        drop(n);
                        joining.failed();
                        if join_said.as_ref() != Some(&e) {
                            join_said = Some(e.clone());
                            core.event(Event::Error(e));
                        }
                    }
                }
            }
        }
    }
}

/// The thread for frames that don't come: covered when their time is there
/// (no packet's arrival says it).
///
/// An ordinary thread, not one of the system's class for sound: it waits for the lock the
/// packets' thread and the status take. That it wakes late now and then is allowed for
/// (`TimedSettings::cover_ahead_ns`).
pub(super) fn late_loop(core: Arc<Core>) {
    while !core.stop.load(Ordering::Relaxed) {
        let wait = core.timed.input.lock_ok().overdue(core.steady_ns());
        // (Never without a pause, however near the next one is.)
        std::thread::sleep(Duration::from_nanos(wait.max(200_000) as u64));
    }
}

/// Joins group `g` (port shared with other listeners) and takes its AUDIO.
pub(super) fn mcast_start(
    core: &Arc<Core>,
    (group, port): (Ipv4Addr, u16),
) -> Result<(Arc<AtomicBool>, JoinHandle<()>), Error> {
    use socket2::{Domain, Protocol, Socket, Type};
    let io = |e: std::io::Error| Error::Io(format!("multicast {group}:{port}: {e}"));
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(io)?;
    s.set_reuse_address(true).map_err(io)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
        .map_err(io)?;
    let iface = core
        .cfg
        .multicast_interface
        .unwrap_or(Ipv4Addr::UNSPECIFIED);
    s.join_multicast_v4(&group, &iface).map_err(io)?;
    s.set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(io)?;
    let sock: UdpSocket = s.into();
    let stop = Arc::new(AtomicBool::new(false));
    let (c, st) = (core.clone(), stop.clone());
    let t = std::thread::Builder::new()
        .name("idn-iem-mcast".into())
        .spawn(move || {
            let mut buf = vec![0u8; wire::MAX_PACKET + 1];
            while !st.load(Ordering::Relaxed) && !c.stop.load(Ordering::Relaxed) {
                let (len, from) = match sock.recv_from(&mut buf) {
                    Ok(got) => got,
                    Err(e) => {
                        wait_after(&e);
                        continue;
                    }
                };
                // (From the desk's machine only: another sender on the group is noise.)
                let desk_ip: Option<IpAddr> = c.net.lock_ok().desk_udp.map(|d| d.ip());
                let ok = desk_ip.is_none_or(|ip| ip == from.ip() || ip.is_loopback());
                if ok {
                    c.packet(&buf[..len], true);
                }
            }
            let _ = sock.leave_multicast_v4(&group, &iface);
            st.store(true, Ordering::Relaxed);
        })
        .map_err(|e| Error::Io(e.to_string()))?;
    Ok((stop, t))
}

/// The push channel's thread: the desk's state in, this phone's changes out, the
/// description fetched again when the flow changes.
pub(super) fn push_loop(core: Arc<Core>) {
    let mut ws: Option<tungstenite::WebSocket<http::Stream>> = None;
    let mut connecting = Retry::new();
    let mut heard = Instant::now();
    // The description fetched again: when last, when next, and the failure told (once
    // while it stays so).
    let mut last_fetch: Option<Instant> = None;
    let mut fetching = Retry::new();
    let mut fetch_said: Option<Error> = None;
    let mut said_down = false;
    let mut last_flush = Instant::now();
    // Whether this channel is subscribed to the desk's meters (a new one isn't).
    let mut meters_asked = false;
    // The mix the desk was told this phone plays, on this channel (§I.8.4).
    let mut told: Option<String> = None;
    while !core.stop.load(Ordering::Relaxed) {
        // (Sooner than its wait when the desk has answered since the last try: it is back.)
        let at_once = core.refetch_now.swap(false, Ordering::SeqCst);
        if core.refetch.load(Ordering::SeqCst)
            && (at_once
                || last_fetch.is_none_or(|t| {
                    t.elapsed() > RETRY_FIRST
                        && (fetching.due() || core.net.lock_ok().last_reply.is_some_and(|r| r > t))
                }))
        {
            // (Before the try: one asked for while it is under way, a new token's, is made
            // after it.)
            core.refetch.store(false, Ordering::SeqCst);
            let done = core.refresh();
            // (From the try's end: one that waited out its time is not made again at once.)
            last_fetch = Some(Instant::now());
            match done {
                Ok(()) => {
                    fetching.worked();
                    fetch_said = None;
                }
                Err(e) => {
                    core.refetch.store(true, Ordering::SeqCst);
                    fetching.failed();
                    core.net.lock_ok().error = Some(e.to_string());
                    core.not_joined(&e);
                    if fetch_said.as_ref() != Some(&e) {
                        fetch_said = Some(e.clone());
                        core.event(Event::Error(e));
                    }
                }
            }
        }
        if ws.is_none() && connecting.due() {
            let token = core.token.lock_ok().clone();
            match core.endpoint.websocket("/api/v1/events", &token) {
                Ok(w) => {
                    let _ = w
                        .get_ref()
                        .tcp()
                        .set_read_timeout(Some(Duration::from_millis(15)));
                    ws = Some(w);
                    meters_asked = false;
                    told = None;
                    heard = Instant::now();
                    connecting.worked();
                    said_down = false;
                    core.push_up.store(true, Ordering::Relaxed);
                    // What was on its way: sent again.
                    for p in core.ctl.lock_ok().pending.values_mut() {
                        if p.inflight.take().is_some() {
                            p.dirty = true;
                        }
                    }
                    core.event(Event::PushConnected);
                }
                Err(e) => {
                    connecting.failed();
                    if !said_down {
                        said_down = true;
                        core.event(Event::PushDisconnected {
                            reason: e.to_string(),
                        });
                    }
                }
            }
        }
        let Some(w) = ws.as_mut() else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let mut down = None;
        let r = w.read();
        // (Anything from the desk, its pings included, is a sign of life: none for 40 s
        // (it pings every 15) and the channel is taken as gone, connected again; a desk
        // that lost power left this side waiting for good.)
        if r.is_ok() {
            heard = Instant::now();
        } else if heard.elapsed() > Duration::from_secs(40) {
            down = Some("the desk went silent".to_owned());
        }
        match r {
            Ok(tungstenite::Message::Text(t)) => {
                if let Ok(v) = serde_json::from_str::<Value>(t.as_str()) {
                    match v["type"].as_str() {
                        Some("state") => core.apply_state(&v["state"]),
                        Some("reply") => core.ack(&v),
                        Some("iem_meters") => core.apply_meters(&v),
                        Some("subscribe") => core.subscribe_reply(&v),
                        _ => {}
                    }
                }
            }
            Ok(tungstenite::Message::Close(_)) => down = Some("closed by the desk".to_owned()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        // (A signal came while it waited, as when the program is stopped for a
                        // moment and goes on: the read is made again.)
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => down = Some(e.to_string()),
        }
        // Refused before: asked again (a new token, or turned on again), the channel given
        // the token first (it was opened with the old one; a channel opened without one
        // answers that it takes none, and is asked as it is).
        if down.is_none()
            && core.meters_retry.swap(false, Ordering::SeqCst)
            && meters_asked
            && core.desk_meters.lock_ok().refused.is_some()
        {
            let token = core.token.lock_ok().clone();
            if !token.is_empty()
                && let Err(e) = w.send(tungstenite::Message::text(
                    json!({ "token": token }).to_string(),
                ))
            {
                down = Some(e.to_string());
            }
            meters_asked = false;
        }
        // The desk's meters asked for, or no longer (idn-iem.md §I.7.1). (Sent is not
        // taken: the desk's reply says, `subscribe_reply`.)
        let want_meters = core.meters_on.load(Ordering::Relaxed);
        if down.is_none() && want_meters != meters_asked {
            let k = if want_meters {
                "subscribe"
            } else {
                "unsubscribe"
            };
            match w.send(tungstenite::Message::text(
                json!({ k: ["iem_meters"] }).to_string(),
            )) {
                Ok(()) => meters_asked = want_meters,
                Err(e) => down = Some(e.to_string()),
            }
        }
        // This phone's changes: at most every 15 ms, the latest value of each control.
        if down.is_none() && last_flush.elapsed() >= Duration::from_millis(15) {
            last_flush = Instant::now();
            let msgs: Vec<String> = {
                let mut c = core.ctl.lock_ok();
                let keys: Vec<String> = c
                    .pending
                    .iter()
                    .filter(|(_, p)| p.dirty)
                    .map(|(k, _)| k.clone())
                    .collect();
                let mut out = Vec::new();
                for k in keys {
                    match c.command(&k) {
                        Some((id, msg)) => {
                            let p = c.pending.get_mut(&k).expect("listed");
                            p.dirty = false;
                            p.inflight = Some(id);
                            out.push(msg.to_string());
                        }
                        None => {
                            c.pending.remove(&k);
                        }
                    }
                }
                // Which mix it plays, for the desk's list of who is on each (its answer
                // not waited for: a refusal changes nothing here).
                let playing = c.mix.as_ref().map(|m| m.id.clone());
                if playing.is_some() && playing != told {
                    let id = c.next_id;
                    c.next_id += 1;
                    out.push(
                        json!({"id": id, "cmd": "iem_playing",
                               "body": {"client": format!("{:016x}", core.client),
                                        "mix": playing}})
                        .to_string(),
                    );
                    told = playing;
                }
                out
            };
            for m in msgs {
                if let Err(e) = w.send(tungstenite::Message::text(m)) {
                    down = Some(e.to_string());
                    break;
                }
            }
        }
        if let Some(reason) = down {
            ws = None;
            core.push_up.store(false, Ordering::Relaxed);
            connecting.failed();
            said_down = true;
            core.event(Event::PushDisconnected { reason });
        }
    }
    if let Some(mut w) = ws {
        let _ = w.close(None);
        let _ = w.flush();
    }
}
