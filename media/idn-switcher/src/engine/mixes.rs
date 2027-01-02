//! The independent mixes each frame (§S.15), each at its own size; a mix's pictures sent on
//! a thread of its own: one drawn on the GPU is read back there, when something wants its
//! samples, so the frame clock never waits for the GPU; and a frame made on the CPU (a
//! wipe's, one of a mix that follows the program) is made there.
//! (On the frame clock a 2160p30 service's vertical mix waited 9–16 ms a frame for the
//! GPU's queue, most of the frame's time.)

use super::*;

/// What the mixes keep from frame to frame, by mix id.
#[derive(Default)]
pub(super) struct Mixes {
    /// The planes made from a mix's last shared picture of the other chroma (4:2:0, made
    /// 4:2:2 once and reused while it is shown; one in 4:2:2 is sent as it is).
    planes: BTreeMap<u32, SharedPlanes>,
    /// The mixes' outputs given the compositor's GPU (§E.27).
    #[cfg(feature = "gpu")]
    pub(super) gpu: std::collections::BTreeSet<u32>,
    /// Each mix's sending thread, for its output as it is now.
    send: BTreeMap<u32, MixSender>,
    /// The scenes with filters or a picture delay of their own, at the mixes' sizes.
    scenes: MixScenes,
    /// `IDN_SWITCHER_GPU_MIXES`: mixes' pictures kept on the GPU (read once, at the clock's
    /// start: a lookup in the environment each frame otherwise).
    #[cfg(feature = "gpu")]
    keep_on_gpu: bool,
}

impl Mixes {
    /// For a run of the clock, its switches read.
    pub(super) fn new() -> Self {
        Mixes {
            #[cfg(feature = "gpu")]
            keep_on_gpu: idn_common::switches::on("IDN_SWITCHER_GPU_MIXES"),
            ..Mixes::default()
        }
    }

    /// This frame of every mix: `tick`, its due time and its stamps (timecode, timestamp).
    pub(super) fn frame(
        &mut self,
        sh: &Shared,
        s: &State,
        pics: &Pictures,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        drawer: &mut SceneDrawer,
        tick: (Instant, (i64, i64)),
    ) {
        use crate::frame::Sampling::S422;
        let (due, stamps) = tick;
        self.planes.retain(|id, _| s.mixes.contains_key(id));
        sh.comp
            .mixes_on_gpu
            .store(drawer.on_gpu(), Ordering::Relaxed);
        if !s.mixes.is_empty() {
            let views = sh.cams.views.lock_ok().clone();
            let outs: BTreeMap<u32, Arc<Output>> = sh.outs.mix_outs.lock_ok().clone();
            #[cfg(feature = "gpu")]
            self.gpu.retain(|id| outs.contains_key(id));
            self.send
                .retain(|id, t| outs.get(id).is_some_and(|o| Arc::ptr_eq(o, &t.out)));
            self.scenes.begin(sh);
            for (id, m) in &s.mixes {
                let Some(o) = outs.get(id) else { continue };
                let tx = self
                    .send
                    .entry(*id)
                    .or_insert_with(|| MixSender::new(o.clone(), sh.alive.clone()));
                let at = (due, (sh.cfg.width, sh.cfg.height));
                // Kept on the GPU (sent from there, read back on the mix's thread only if
                // something wants the samples: nothing waits for the GPU here).
                #[cfg(feature = "gpu")]
                if drawer.on_gpu() {
                    // (After a failure the outputs stay in memory.)
                    if !self.gpu.contains(id)
                        && !sh.comp.gpu_lost.load(Ordering::Relaxed)
                        && let Some(hand) = sh.comp.gpu_hand.lock_ok().clone()
                    {
                        o.use_gpu(Some(hand));
                        self.gpu.insert(*id);
                    }
                    drawer.keep_mix = self.keep_on_gpu;
                }
                let frame = if m.follow {
                    compose_following(m, pics, scene_defs, drawer, &views, at)
                } else {
                    let shows = (self.scenes).of((*id, m), pics, scene_defs, drawer, at.1);
                    compose_mix(m, shows, scene_defs, drawer, &views, at)
                };
                drawer.keep_mix = false;
                let composed = match frame {
                    MixFrame::Made(c) => c,
                    // Its pictures of this frame: made on the mix's thread.
                    MixFrame::ToMake(f) => {
                        tx.send(MixJob::Make(f, stamps), &m.dropped);
                        continue;
                    }
                };
                let planes = match composed {
                    #[cfg(feature = "gpu")]
                    Composed::Owned(f) if f.gpu.is_some() => {
                        // (An output without the GPU, as after a failure, always takes it
                        // from memory: what took its pictures there would get none.)
                        let job = if self.gpu.contains(id) {
                            MixJob::Gpu(f, (m.width, m.height), stamps)
                        } else {
                            MixJob::Read(f, (m.width, m.height), stamps)
                        };
                        tx.send(job, &m.dropped);
                        continue;
                    }
                    // (In 4:2:2 always: a mix goes to receivers, §S.2a.)
                    Composed::Owned(f) => f.into_422().into_shared_planes(),
                    // Passed through as it is, or converted once while it is shown.
                    Composed::Shared(f) => {
                        planes_of_shared(&f, S422, self.planes.entry(*id).or_default()).0
                    }
                };
                let mut pf = planar(planes, m.width, m.height);
                (pf.timecode, pf.timestamp) = (Some(stamps.0), Some(stamps.1));
                tx.send(MixJob::Planes(pf), &m.dropped);
            }
        } else {
            self.send.clear();
            self.scenes.none();
        }
    }

    /// The frame's mixes are made: the pictures they were done with, to be dropped on another
    /// thread.
    pub(super) fn over(&mut self) -> Gone {
        self.scenes.over()
    }
}

/// What a mix's pictures kept on the GPU are read back through.
#[cfg(feature = "gpu")]
pub(super) type MixReads = Arc<crate::frame::ReadBack>;
/// (Without the GPU: nothing.)
#[cfg(not(feature = "gpu"))]
#[derive(Default)]
pub(super) struct MixReads(());

pub(super) enum MixJob {
    /// A frame still to be made on the CPU, with its stamps (timecode, timestamp).
    Make(FrameToMake, (i64, i64)),
    /// Composed on the CPU, ready to send.
    Planes(PlanarFrame),
    /// Kept on the GPU, at its size, with the frame's stamps (timecode, timestamp).
    #[cfg(feature = "gpu")]
    Gpu(Frame, (usize, usize), (i64, i64)),
    /// The same, for an output without the GPU: always read back.
    #[cfg(feature = "gpu")]
    Read(Frame, (usize, usize), (i64, i64)),
}

/// The thread sending one mix's output; ends when this is dropped.
pub(super) struct MixSender {
    pub(super) out: Arc<Output>,
    tx: std::sync::mpsc::SyncSender<MixJob>,
}

impl MixSender {
    /// (`alive` is let go once its thread has let go of `out`.)
    pub(super) fn new(out: Arc<Output>, alive: Alive) -> MixSender {
        let (tx, rx) = std::sync::mpsc::sync_channel::<MixJob>(1);
        let o = out.clone();
        let reads = MixReads::default();
        let spawned = std::thread::Builder::new()
            .name("idn-switcher-mix".into())
            .spawn(move || {
                // (Let go in the other order: the jobs and the output first.)
                let (_alive, o, rx, reads) = (alive, o, rx, reads);
                let work = || {
                    for job in &rx {
                        match job {
                            MixJob::Make(f, stamps) => {
                                let (w, h) = f.size();
                                let made = f.make(&reads);
                                // (In 4:2:2 always: a mix goes to receivers, §S.2a.)
                                let mut pf = planar(made.into_422().into_shared_planes(), w, h);
                                (pf.timecode, pf.timestamp) = (Some(stamps.0), Some(stamps.1));
                                let _ = o.send_planes(pf);
                                #[cfg(feature = "gpu")]
                                reads.let_go_unused();
                            }
                            MixJob::Planes(pf) => {
                                let _ = o.send_planes(pf);
                            }
                            #[cfg(feature = "gpu")]
                            MixJob::Gpu(f, (w, h), stamps) => {
                                send_gpu(&o, f, (w, h), stamps, &reads);
                                // (Nobody wants its samples for now: no buffers kept for it.)
                                reads.let_go_unused();
                            }
                            #[cfg(feature = "gpu")]
                            MixJob::Read(f, (w, h), stamps) => {
                                let planes = read_kept(&f, &reads).into_shared_planes();
                                let mut pf = planar(planes, w, h);
                                (pf.timecode, pf.timestamp) = (Some(stamps.0), Some(stamps.1));
                                let _ = o.send_planes(pf);
                                reads.let_go_unused();
                            }
                        }
                    }
                };
                // (Started again after a panic, as the frame clock is: the mix goes on. It
                // ends with its jobs.)
                idn_common::heartbeat::keep_running(
                    "a mix's sender",
                    &AtomicBool::new(false),
                    &idn_common::heartbeat::Heartbeat::new(),
                    work,
                );
            });
        if let Err(e) = spawned {
            idn_open_protocol::log::log(&format!("switcher: a mix's sender didn't start ({e})"));
        }
        MixSender { out, tx }
    }

    /// Hands a frame over; dropped while the one before is still being sent (the mix is
    /// late, as a frame clock that is late skips) and counted in `dropped`. (Not counted, a
    /// mix that stuttered looked well.)
    pub(super) fn send(&self, job: MixJob, dropped: &AtomicU64) {
        if self.tx.try_send(job).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A mix's picture `f` kept on the GPU, read back through the mix's `reads`.
#[cfg(feature = "gpu")]
pub(super) fn read_kept(f: &Frame, reads: &MixReads) -> Frame {
    match &f.gpu {
        Some(g) => Frame::on_gpu(g.picture.clone(), g.hand.clone(), reads.clone()).pixels(),
        None => f.pixels(),
    }
}

/// A picture on the GPU: read back if something wants its samples (else only its sizes:
/// the GPU's receivers, recorder and encoder take it there). `reads`: this mix's.
#[cfg(feature = "gpu")]
fn send_gpu(o: &Output, f: Frame, (w, h): (usize, usize), stamps: (i64, i64), reads: &MixReads) {
    let Some(g) = f.gpu.clone() else { return };
    let from = g.picture.planes.clone();
    let wanted = o.samples_wanted();
    let planes = if wanted {
        read_kept(&f, reads).into_shared_planes()
    } else {
        Arc::new(
            from.iter()
                .map(|p| Plane {
                    width: p.width as usize,
                    height: p.height as usize,
                    data: Vec::new(),
                })
                .collect(),
        )
    };
    let mut pf = planar(planes, w, h);
    (pf.timecode, pf.timestamp) = (Some(stamps.0), Some(stamps.1));
    let _ = if wanted {
        o.send_planes_gpu(pf, &g.picture.buffer, &from)
    } else {
        o.send_planes_gpu_sizes(pf, &g.picture.buffer, &from)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame its busy sender can't take is dropped and counted.
    #[test]
    fn a_frame_a_busy_mix_drops_is_counted() {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let out = Output::new(&publisher, OutputConfig::new("Mix")).unwrap();
        // (Its thread is busy: nothing is taken until the test does.)
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let sender = MixSender {
            out: Arc::new(out),
            tx,
        };
        let dropped = AtomicU64::new(0);
        let send = || {
            let planes = Frame::solid(16, 16, Ycc(60, 128, 128)).into_shared_planes();
            sender.send(MixJob::Planes(planar(planes, 16, 16)), &dropped);
            dropped.load(Ordering::Relaxed)
        };
        assert_eq!((send(), send(), send()), (0, 1, 2));
        assert!(rx.try_recv().is_ok());
        assert_eq!(send(), 2);
    }
}
