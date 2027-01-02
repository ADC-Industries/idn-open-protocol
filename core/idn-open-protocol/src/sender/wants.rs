//! What a sender's receivers and taps want: pictures, how much sound, and its status.

use super::*;

impl ClientSlot {
    /// A receiver [`Sender::receivers`] counts: it asked for streams (not a probe, nor a
    /// connection still negotiating) and its connection is up.
    fn counted(&self) -> bool {
        self.shared.active.load(Ordering::Relaxed) && self.shared.writer.lock_ok().is_some()
    }

    /// The frames skipped for it, once it is a receiver: a probe, or a connection still
    /// negotiating, is behind on nothing.
    fn skipped(&self) -> u64 {
        if self.shared.active.load(Ordering::Relaxed) {
            self.shared.skipped.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// Of those, the ones while it read this machine's memory, and while it took its pictures
    /// on the GPU.
    fn skipped_here(&self) -> (u64, u64) {
        let sh = &self.shared;
        if !sh.active.load(Ordering::Relaxed) {
            return (0, 0);
        }
        (
            sh.skipped_memory.load(Ordering::Relaxed),
            sh.skipped_gpu.load(Ordering::Relaxed),
        )
    }

    /// It is taken off the sender's list: its skipped frames stay in the sender's total.
    pub(super) fn gone(&self) {
        let t = &self.shared.totals;
        let (memory, gpu) = self.skipped_here();
        for (total, n) in [
            (&t.skipped_for_gone, self.skipped()),
            (&t.skipped_for_gone_memory, memory),
            (&t.skipped_for_gone_gpu, gpu),
        ] {
            total.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// A receiver taking pictures: its session runs, it asked for streams, video among them.
    fn takes_video(&self) -> bool {
        !self.tx.is_closed()
            && self.shared.active.load(Ordering::Relaxed)
            && self.shared.video.load(Ordering::Relaxed)
    }

    /// As [`takes_video`](Self::takes_video), from the moment it asked for them: before its
    /// first frame, which sets `video`.
    fn asked_pictures(&self) -> bool {
        !self.tx.is_closed()
            && self.shared.active.load(Ordering::Relaxed)
            && self.shared.asked_video.load(Ordering::Relaxed)
    }

    /// A connection still negotiating: it may yet ask for pictures, and the ones sent
    /// meanwhile wait in its queue.
    fn starting(&self) -> bool {
        !self.tx.is_closed() && !self.shared.active.load(Ordering::Relaxed)
    }
}

impl ClientShared {
    /// `n` pictures passed over for this receiver, which was behind: counted (§E.5
    /// `v_skipped`), and by how it takes its pictures now.
    pub(super) fn passed_over(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.skipped.fetch_add(n, Ordering::Relaxed);
        let on_gpu = match SmallWay::of(self) {
            SmallWay::Samples => Some(false),
            SmallWay::Gpu => Some(true),
            _ if self.machine_ok.load(Ordering::Relaxed) != 0
                && self.ring_pictures.load(Ordering::Relaxed) =>
            {
                Some(self.machine_gpu.load(Ordering::Relaxed))
            }
            _ => None,
        };
        match on_gpu {
            Some(true) => self.skipped_gpu.fetch_add(n, Ordering::Relaxed),
            Some(false) => self.skipped_memory.fetch_add(n, Ordering::Relaxed),
            None => 0,
        };
    }
}

/// The receivers among `clients`: those counted ([`ClientSlot::counted`]), one that takes
/// the output over two networks at once (a session on each, `x_idn_road`) only once.
fn receivers_of(clients: &[ClientSlot]) -> Vec<&ClientSlot> {
    let mut roads = std::collections::HashSet::<String>::new();
    clients
        .iter()
        .filter(|c| c.counted())
        .filter(|c| {
            let road = c.shared.road.lock_ok();
            road.is_empty() || roads.insert(road.clone())
        })
        .collect()
}

impl Sender {
    /// Calls `f` with every frame sent from now on (pictures and audio), until
    /// [`untap`](Self::untap). `f` must return at once (queue the work elsewhere).
    pub fn tap(&self, f: FrameTap) -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.taps.lock_ok().push((id, f));
        id
    }

    /// As [`tap`](Self::tap), wanting pictures only while `wanted` says so (a gateway
    /// with nowhere to send them): its pictures may then stay on the GPU
    /// ([`samples_wanted`](Self::samples_wanted)).
    pub fn tap_while(&self, wanted: Arc<dyn Fn() -> bool + Send + Sync>, f: FrameTap) -> u64 {
        let id = self.tap(f);
        self.tap_wanted.lock_ok().insert(id, wanted);
        id
    }

    /// Counts tap `id` as one that takes pictures but not 4:2:0 ones (an input of this
    /// process with `accept_420` off, §E.16.4), until [`untap`](Self::untap).
    pub(crate) fn tap_needs_422(&self, id: u64) {
        self.taps_422.lock_ok().insert(id);
    }

    /// Counts tap `id` as one that reads samples left where they are itself, on a thread of
    /// its own (an input of this process), until [`untap`](Self::untap): it is given such
    /// pictures too ([`Planes8::later`](crate::picture::Planes8::later)), and may find one
    /// taken back.
    pub(crate) fn tap_reads_later(&self, id: u64) {
        self.taps_later.lock_ok().insert(id);
    }

    /// Stops a [`tap`](Self::tap).
    pub fn untap(&self, id: u64) {
        self.taps.lock_ok().retain(|t| t.0 != id);
        self.tap_wanted.lock_ok().remove(&id);
        self.taps_422.lock_ok().remove(&id);
        self.taps_later.lock_ok().remove(&id);
        #[cfg(feature = "gpu")]
        self.gpu_taps.lock_ok().remove(&id);
    }

    /// Whether anything wants this output's pictures with their samples, in this memory:
    /// a receiver over the network, or on this machine reading shared memory other than
    /// on the GPU, multicast, a tap not on the GPU that wants pictures now. While nothing
    /// does, an application with its picture on the GPU need not bring it back
    /// (`Output::send_planes_gpu_sizes`).
    pub fn samples_wanted(&self) -> bool {
        self.samples_wanted_but(false)
    }

    /// As [`samples_wanted`](Self::samples_wanted), not counting receivers taking pictures
    /// through this machine's picture ring (§E.26): while it is false and `samples_wanted`
    /// true, only they want the samples, which [`send_filled`](Self::send_filled) writes
    /// straight into the ring.
    pub fn samples_wanted_off_ring(&self) -> bool {
        self.samples_wanted_but(true)
    }

    pub(super) fn samples_wanted_but(&self, ring: bool) -> bool {
        // (Its receivers aren't left to the list below: one whose SpeedHQ the GPU can
        // encode wants no samples there, and the stream has no picture without them.)
        if self.multicast_taken() {
            return true;
        }
        if self.taps_take_samples(true) {
            return true;
        }
        // (Receivers whose SpeedHQ the GPU encodes take pictures only there, §E.27.)
        #[cfg(feature = "gpu")]
        let (gpu_shq, gpu_made) = (self.cache.gpu.ready(), self.cache.gpu.made());
        #[cfg(not(feature = "gpu"))]
        let (gpu_shq, gpu_made) = (false, false);
        #[cfg(feature = "gpu")]
        let codec_gpu = self.codec_hub.as_ref().is_some_and(|h| h.gpu_there());
        self.clients.lock_ok().iter().any(|c| {
            let sh = &c.shared;
            if !c.takes_video() {
                return false;
            }
            // One that asked for a smaller picture: as that comes to it (its sound may come
            // through the full picture's rings all the while).
            let way = SmallWay::of(sh);
            match way {
                SmallWay::Samples => return true,
                SmallWay::Gpu => return false,
                SmallWay::Full | SmallWay::Connection => {}
            }
            if way == SmallWay::Full && sh.machine_ok.load(Ordering::Relaxed) != 0 {
                // A receiver that took the rings: on the GPU, it wants none here; else the
                // picture ring is written from the samples. (Counted out while the GPU
                // encoded SpeedHQ for it, a network receiver beside it kept the samples
                // from ever reaching the ring, and it was served over the connection.)
                return !sh.machine_gpu.load(Ordering::Relaxed)
                    && !(ring && sh.ring_pictures.load(Ordering::Relaxed));
            }
            // A receiver of a shared encoder that takes pictures from the GPU wants none
            // here (§E.27).
            #[cfg(feature = "gpu")]
            if codec_gpu
                && sh.coded.load(Ordering::Relaxed)
                && sh.slot.lock_ok().as_ref().is_some_and(|s| s.gpu.ready())
            {
                return false;
            }
            // (One that may take the ring waits for the first picture the GPU encodes:
            // the ring needs samples for it to switch to.)
            let ready = gpu_shq || (gpu_made && !sh.ext.lock_ok().has("machine"));
            !(ready && sh.gpu_shq.load(Ordering::Relaxed))
        })
    }

    /// Whether a tap wants pictures that come with their samples now. (Taps on the GPU take
    /// theirs there; [those that read them themselves](Self::tap_reads_later) take one
    /// without.)
    pub(crate) fn taps_want_samples(&self) -> bool {
        self.taps_take_samples(false)
    }

    /// Whether a tap wants pictures' samples in this process's memory now; those that read
    /// them themselves counted when `later` says so.
    fn taps_take_samples(&self, later: bool) -> bool {
        let mut not = match later {
            true => std::collections::HashSet::new(),
            false => self.taps_later.lock_ok().clone(),
        };
        #[cfg(feature = "gpu")]
        not.extend(self.gpu_taps.lock_ok().iter().copied());
        // (Written to only with the GPU.)
        #[cfg(not(feature = "gpu"))]
        let _ = &mut not;
        self.tap_wants_but(|id| not.contains(&id))
    }

    /// A receiver is on the multicast stream. (Counted as its session serves its first
    /// frame, of sound or a picture's sizes too.)
    pub(super) fn multicast_taken(&self) -> bool {
        let (full, proxy) = *self.mc_demand.lock_ok();
        full + proxy > 0
    }

    /// Whether anything takes this output's pictures now: a tap that wants some, a receiver
    /// that asked for them, or multicast with a receiver on it. Unlike
    /// [`needs_pictures`](Self::needs_pictures) and [`samples_wanted`](Self::samples_wanted)
    /// it counts a receiver before its first picture: a source that makes none while nothing
    /// takes them asks this one (those two stay false until the receiver has had a frame, so
    /// it would never get any).
    pub fn pictures_taken(&self) -> bool {
        self.multicast_taken()
            || self.tap_wants_but(|_| false)
            || self
                .clients
                .lock_ok()
                .iter()
                .any(ClientSlot::asked_pictures)
    }

    /// [`pictures_taken`](Self::pictures_taken), or a connection is still negotiating: the
    /// one picture of a source that sends it once must not be missed by a receiver just
    /// coming.
    pub(crate) fn pictures_awaited(&self) -> bool {
        self.clients.lock_ok().iter().any(ClientSlot::starting) || self.pictures_taken()
    }

    /// Whether a tap wants pictures now, those `skip` names left out: one that doesn't say
    /// always does. The taps and what each wants are copied out and asked with no lock
    /// held: the `wanted` closures are a gateway's own (they were called under three of the
    /// output's locks, taken in another order than `gpu_only_why`'s).
    pub(super) fn tap_wants_but(&self, skip: impl Fn(u64) -> bool) -> bool {
        let ids: Vec<_> = self.taps.lock_ok().iter().map(|t| t.0).collect();
        let wanted: Vec<_> = {
            let w = self.tap_wanted.lock_ok();
            ids.into_iter()
                .filter(|&id| !skip(id))
                .map(|id| w.get(&id).cloned())
                .collect()
        };
        wanted.iter().any(|w| w.as_ref().is_none_or(|w| w()))
    }

    /// Whether anything needs this output's decoded pictures: a tap (recorder, gateway)
    /// that wants pictures now, or a receiver that wants video and isn't on a shared encoder
    /// passing compressed pictures through (SpeedHQ, an encode, one still being set up). A
    /// source of compressed pictures (a file) may skip making them while none does.
    pub fn needs_pictures(&self) -> bool {
        let why = self.needs_why();
        let mut last = self.needs_why.lock_ok();
        if *last != why {
            crate::log::log(&match &why {
                Some(w) => format!("pictures needed: {w}"),
                None => "pictures not needed: every receiver passes compressed pictures".into(),
            });
            *last = why.clone();
        }
        why.is_some()
    }

    /// What needs the decoded pictures now ([`needs_pictures`](Self::needs_pictures)), if
    /// anything.
    pub(super) fn needs_why(&self) -> Option<String> {
        if self.tap_wants_but(|_| false) {
            return Some("a tap (recording or stream)".into());
        }
        // (Looked at with the list let go: every block sent needs it.)
        let clients = self.clients.lock_ok().clone();
        clients.iter().find_map(|c| {
            let sh = &c.shared;
            if !c.takes_video() {
                return None;
            }
            let name = sh.name.lock_ok().clone();
            match sh.slot.lock_ok().as_ref() {
                None => Some(format!("receiver {name} (SpeedHQ)")),
                Some(s) if !s.passing.load(Ordering::Relaxed) => Some(format!(
                    "receiver {name} ({} encoded here, not passed through)",
                    s.key.codec.name()
                )),
                Some(_) => None,
            }
        })
    }

    /// Monitoring snapshot: receivers, encryption, skips, tally and totals.
    pub fn status(&self) -> SenderStatus {
        let mut st = SenderStatus::default();
        // (Looked at with the list let go: every block sent needs it. The total of those
        // that went is read with it: none is counted twice.)
        let (gone, mut memory, mut gpu, clients) = {
            let clients = self.clients.lock_ok();
            let t = &self.totals;
            (
                t.skipped_for_gone.load(Ordering::Relaxed),
                t.skipped_for_gone_memory.load(Ordering::Relaxed),
                t.skipped_for_gone_gpu.load(Ordering::Relaxed),
                clients.clone(),
            )
        };
        for (m, g) in clients.iter().map(ClientSlot::skipped_here) {
            memory += m;
            gpu += g;
        }
        st.skipped = gone + clients.iter().map(ClientSlot::skipped).sum::<u64>();
        st.skipped_by = SkippedBy {
            connection: st.skipped.saturating_sub(memory + gpu),
            memory,
            gpu,
        };
        st.waited.dropped = st.skipped;
        let now = Instant::now();
        for c in receivers_of(&clients) {
            st.receivers += 1;
            let w = c.tx.waited(now);
            st.waited.waiting += w.waiting;
            st.waited.oldest = st.waited.oldest.max(w.oldest);
            let way = SmallWay::of(&c.shared);
            let small = matches!(way, SmallWay::Samples | SmallWay::Gpu)
                && c.shared.small_ok.lock_ok().is_some();
            let on_ring = small || c.shared.machine_ok.load(Ordering::Relaxed) != 0;
            let on_gpu = if small {
                way == SmallWay::Gpu
            } else {
                c.shared.machine_gpu.load(Ordering::Relaxed)
            };
            st.machine_readers += usize::from(on_ring);
            st.gpu_readers += usize::from(on_ring && on_gpu);
            st.small_readers += usize::from(small);
            st.encrypted += usize::from(c.shared.encrypted.load(Ordering::Relaxed));
            let (p, v) = *c.shared.tally.lock_ok();
            st.on_program |= p;
            st.on_preview |= v;
            st.per_receiver.push((
                c.shared.name.lock_ok().clone(),
                c.shared.quality.load(Ordering::Relaxed),
                c.shared.skipped.load(Ordering::Relaxed),
                c.shared.audio_dropped.load(Ordering::Relaxed),
            ));
            st.per_receiver_group_q
                .push(Some(c.shared.group_quality.load(Ordering::Relaxed)).filter(|&q| q > 0));
        }
        drop(clients);
        let t = &self.totals;
        st.sent = (
            t.video_frames.load(Ordering::Relaxed),
            t.video_bytes.load(Ordering::Relaxed),
            t.audio_frames.load(Ordering::Relaxed),
            t.audio_bytes.load(Ordering::Relaxed),
        );
        st.metadata_sent = (
            t.metadata_frames.load(Ordering::Relaxed),
            t.metadata_bytes.load(Ordering::Relaxed),
        );
        (st.sound_late_turns, st.sound_worst_turn) = self.sound.turns();
        st.sound_threads = self.sound.threads();
        st.sound_dropped = t.audio_dropped.load(Ordering::Relaxed);
        st.shq_encodes = self.cache.shq.encodes();
        if let Some(hub) = self.cache.codec.get() {
            st.codec_encoders = hub
                .slots
                .lock_ok()
                .iter()
                .filter(|s| !s.subscribers.lock_ok().is_empty())
                .count();
            st.codec_encoded = hub.encoded.load(Ordering::Relaxed);
        }
        st
    }

    /// Latest health reports from receivers with `stats/1` active: (receiver name, report).
    pub fn receiver_reports(&self) -> Vec<(String, crate::ext::ReceiverReport)> {
        self.clients
            .lock_ok()
            .iter()
            .filter_map(|c| {
                c.shared
                    .report
                    .lock_ok()
                    .clone()
                    .map(|r| (c.shared.name.lock_ok().clone(), r))
            })
            .collect()
    }

    /// The receivers [`receivers`](Self::receivers) counts, by name, each with its
    /// latest health report (`None` until the first arrives).
    pub fn listeners(&self) -> Vec<(String, Option<crate::ext::ReceiverReport>)> {
        receivers_of(&self.clients.lock_ok())
            .into_iter()
            .map(|c| {
                (
                    c.shared.name.lock_ok().clone(),
                    c.shared.report.lock_ok().clone(),
                )
            })
            .collect()
    }

    /// Receivers in an accepted session. Connections still negotiating, or being held
    /// after a refusal (§E.8.5), are not counted.
    pub fn receivers(&self) -> usize {
        receivers_of(&self.clients.lock_ok()).len()
    }

    /// The receivers of SpeedHQ pictures that didn't say they take 4:2:0 ones (`x_idn_420`,
    /// §E.16.4): NDI receivers, and IDN ones that turned it off; and this process's inputs
    /// of this output that turned it off (taking its frames in-process, `InputConfig::local`).
    pub fn receivers_needing_422(&self) -> usize {
        let taps = self.taps_422.lock_ok().len();
        taps + receivers_of(&self.clients.lock_ok())
            .into_iter()
            .filter(|c| {
                // (One that takes no pictures, or takes them from a shared H.264/
                // HEVC/AV1 encoder, 4:2:0 anyway, has no say.)
                c.shared.asked_video.load(Ordering::Relaxed)
                    && !c.shared.coded.load(Ordering::Relaxed)
                    && !c.shared.takes_420.load(Ordering::Relaxed)
            })
            .count()
    }

    /// Compressed video (§E.18): access units passed through as they came (R.12), and
    /// encoded here.
    pub fn codec_counts(&self) -> (u64, u64) {
        self.codec_hub.as_ref().map_or((0, 0), |h| {
            (
                h.passed.load(Ordering::Relaxed),
                h.encoded.load(Ordering::Relaxed),
            )
        })
    }

    /// A receiver gets compressed video from a shared encoder that may take pictures from
    /// the GPU (one hasn't failed to lately): the application sends them there too.
    #[cfg(feature = "gpu")]
    pub(super) fn codec_gpu_sessions(&self) -> bool {
        self.codec_hub.as_ref().is_some_and(|h| h.gpu_there())
            && self.clients.lock_ok().iter().any(|c| {
                c.takes_video()
                    && c.shared.coded.load(Ordering::Relaxed)
                    && c.shared
                        .slot
                        .lock_ok()
                        .as_ref()
                        .is_some_and(|s| s.gpu.may_try())
            })
    }

    /// A receiver gets SpeedHQ from this output's own encode (not a shared hardware
    /// encoder's, not the rings on this machine).
    #[cfg(feature = "gpu")]
    pub(super) fn shq_sessions(&self) -> bool {
        self.clients.lock_ok().iter().any(|c| {
            c.takes_video()
                && !c.shared.coded.load(Ordering::Relaxed)
                && match SmallWay::of(&c.shared) {
                    SmallWay::Full => c.shared.machine_ok.load(Ordering::Relaxed) == 0,
                    way => way == SmallWay::Connection,
                }
        })
    }
}
