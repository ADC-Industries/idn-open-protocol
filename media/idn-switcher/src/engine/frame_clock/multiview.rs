//! The multiview's job, handed over by the frame clock to a thread of its own that draws
//! it.

use super::*;

impl Clock {
    /// The multiview, about 15 times a second, while it's sent or looked at: a job for
    /// its thread with the program `out` at its tile's size, this frame's pictures and its
    /// `usage` (its tally). Not drawn while its output is on but nothing takes its pictures (its
    /// inputs stay received: that is [`multiview_wanted`]'s): from the next one on after a
    /// receiver asks.
    pub(super) fn send_multiview(
        &mut self,
        sh: &Shared,
        out: Option<&Composed>,
        s: &State,
        (inputs, pics): (&BTreeMap<u32, Arc<Slot>>, &Pictures),
        scene_defs: &Arc<BTreeMap<u32, Vec<crate::scene::Item>>>,
        usage: &Arc<Usage>,
    ) {
        let (w, h) = (self.w, self.h);
        // (As the multiview output's rate says.)
        let every = u64::from(multiview_every(sh.cfg.fps));
        let wanted = multiview_wanted(sh);
        if let Some(out) = out
            && wanted
            && self.k.is_multiple_of(every)
            && self.multiview_taken(sh)
        {
            // The program at its tile's size: on the GPU, shrunk there and read back (the
            // whole 2160p program was read back every frame for it); else scaled
            // here (the multiview's thread gets no 4K picture to copy). (Its largest
            // program tile's; none: a small one, for the API's look at it.)
            let layout = layout_of(sh, inputs);
            let (tw, th) = layout
                .iter()
                .filter(|t| t.kind == crate::multiview::TileKind::Program)
                .map(|t| crate::multiview::picture_size(t.pixels()))
                .max_by_key(|(a, b)| a * b)
                .unwrap_or((w / 4, h / 4));
            let (tw, th) = (tw.max(2) & !1, th.max(1));
            #[allow(unused_mut)]
            let mut small = None;
            // (Read back on the multiview's thread: waited for here, it lengthened the
            // frame.)
            #[cfg(feature = "gpu")]
            if out.y().is_empty()
                && let Some(g) = self.gpu.as_mut()
                && let Some((pic, hand)) = g.program_small_on_gpu(tw, th)
            {
                small = Some(MultiviewProgram::OnGpu(pic, hand, (tw, th)));
            }
            if small.is_none() && !out.y().is_empty() {
                small = Some(MultiviewProgram::Here(out.fitted(tw, th)));
            }
            if let Some(program) = small {
                let sent = self.mv_jobs.try_send(MultiviewJob {
                    state: s.clone(),
                    pictures: of_layout(&layout, s, scene_defs, pics),
                    scenes: scene_defs.clone(),
                    usage: usage.clone(),
                    layout,
                    program: Some(program),
                    size: (w, h),
                });
                if sent.is_ok()
                    && let Some(o) = sh.mv.multiview_out.lock_ok().as_ref()
                {
                    self.mv_drawn = Arc::downgrade(o);
                }
            }
        }
    }

    /// Whether the multiview (wanted: [`multiview_wanted`]) is drawn now: someone looks at
    /// it through the API, something takes its output's pictures, or it is that output's
    /// first (what the GPU makes once for it is then made before anyone looks). While it
    /// isn't, the last one drawn is let go: the API is never given an old picture.
    fn multiview_taken(&self, sh: &Shared) -> bool {
        // (A copy, let go at once: `Switcher::multiview_output` waits for it.)
        let out = sh.mv.multiview_out.lock_ok().clone();
        let Some(o) = out else { return true };
        let taken = !std::ptr::eq(self.mv_drawn.as_ptr(), Arc::as_ptr(&o))
            || o.pictures_taken()
            || Instant::now() < *sh.mv.multiview_wanted.lock_ok();
        if !taken {
            sh.mv.multiview.lock_ok().1 = None;
        }
        taken
    }
}

/// The multiview drawn on a thread of its own: its tiles (each input's picture
/// scaled to its tile) took 30-140 ms of a 2160p frame on this one, the program's frames
/// late meanwhile. One waiting at most: one that comes while it draws goes.
pub(super) fn spawn_multiview_worker(
    sh: &Arc<Shared>,
) -> std::sync::mpsc::SyncSender<MultiviewJob> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<MultiviewJob>(1);
    let shared = Arc::downgrade(sh);
    let _ = std::thread::Builder::new()
        .name("idn-switcher-mv".into())
        .spawn(move || multiview_worker(&shared, rx));
    tx
}

/// The frame's pictures a multiview of `layout` shows, and no others.
fn of_layout(
    layout: &[crate::multiview::TileSpec],
    s: &State,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    pics: &Pictures,
) -> Pictures {
    let ids = layout.iter().flat_map(|t| tile_shows(t.kind, s, scenes));
    pics.only(&ids.collect())
}

/// What the multiview's thread draws from: the state, the inputs with the frame's pictures,
/// the scenes, what is in use (its tally), the layout and the program at its tile's size, as
/// the frame clock had them.
pub(in crate::engine) struct MultiviewJob {
    pub(in crate::engine) state: State,
    /// Those its layout shows, each let go with the last tile that shows it.
    pub(in crate::engine) pictures: Pictures,
    pub(in crate::engine) scenes: Arc<BTreeMap<u32, Vec<crate::scene::Item>>>,
    /// The frame's usage: what is on air and on preview.
    pub(in crate::engine) usage: Arc<Usage>,
    pub(in crate::engine) layout: Vec<crate::multiview::TileSpec>,
    /// Taken by the multiview's thread (moved into its tile, not copied).
    program: Option<MultiviewProgram>,
    size: (usize, usize),
}

#[cfg(test)]
impl MultiviewJob {
    /// One with no program picture and nothing in use, for [`multiview_frame`] itself.
    pub(in crate::engine) fn for_test(
        (state, layout): (&State, &[crate::multiview::TileSpec]),
        pictures: &Pictures,
        scenes: Arc<BTreeMap<u32, Vec<crate::scene::Item>>>,
    ) -> MultiviewJob {
        MultiviewJob {
            state: state.clone(),
            pictures: of_layout(layout, state, &scenes, pictures),
            scenes,
            usage: Arc::default(),
            layout: layout.to_vec(),
            program: None,
            size: (0, 0),
        }
    }
}

/// The multiview's program picture: here, or shrunk on the GPU and still to be read back
/// (its size).
enum MultiviewProgram {
    Here(Frame),
    #[cfg(feature = "gpu")]
    OnGpu(
        idn_open_protocol::gpu::GpuPicture,
        idn_open_protocol::gpu::GpuHandIn,
        (usize, usize),
    ),
}

/// Draws the multiview from each job (see `frame_clock`), until the switcher goes.
fn multiview_worker(
    shared: &std::sync::Weak<Shared>,
    jobs: std::sync::mpsc::Receiver<MultiviewJob>,
) {
    let mut mv_preview: Option<PreviewTile> = None;
    #[cfg(feature = "gpu")]
    let down = idn_open_protocol::gpu::ReadBuffers::default();
    // Shown for an empty bus: made again only for another size (a program-size picture
    // was made for every job, 15 a second).
    let mut black_kept: Option<Arc<Frame>> = None;
    while let Ok(mut job) = jobs.recv() {
        let Some(sh) = shared.upgrade() else { return };
        let (w, h) = job.size;
        let black = match black_kept.take() {
            Some(b) if (b.width, b.height) == (w, h) => b,
            _ => Arc::new(Frame::black(w, h)),
        };
        black_kept = Some(black.clone());
        let program = match job.program.take() {
            Some(MultiviewProgram::Here(f)) => f,
            #[cfg(feature = "gpu")]
            Some(MultiviewProgram::OnGpu(small, hand, (tw, th))) => {
                match crate::gpu::read_small(&small, &hand, tw, th, &down) {
                    Some(f) => f,
                    None => continue,
                }
            }
            None => continue,
        };
        multiview_frame(&sh, &mut job, Arc::new(program), &black, &mut mv_preview);
    }
}
