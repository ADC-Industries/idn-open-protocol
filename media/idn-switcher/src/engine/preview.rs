//! The preview output (§S.7, §S.25): its input's sound sent by the frame clock, its
//! pictures made and sent on a thread of its own. They are drawn and encoded on the
//! compositor's GPU where there is one, and read back from there only while something wants
//! their samples; without one they are fitted there on the CPU. (Read back on the frame
//! clock, they held up the frame behind the program; and each was encoded on the CPU.)

use super::*;
use crate::frame::Sampling::S422;

/// What the frame clock keeps of the preview output: the inputs whose sound it carries and
/// the thread its pictures go to (none without a preview output).
pub(super) struct PreviewOut {
    from: Vec<(u32, u32)>,
    /// Where its lane is in the input's time, and the last lags between it and its picture.
    place: Place,
    lags: Lags,
    pictures: Option<PreviewSender>,
}

impl PreviewOut {
    /// For a run of the clock; its pictures drawn by `drawer`.
    pub(super) fn new(sh: &Shared, drawer: SceneDrawer) -> Self {
        let size = (sh.cfg.width, sh.cfg.height);
        PreviewOut {
            from: Vec::new(),
            place: Place::default(),
            lags: Lags::default(),
            pictures: sh
                .outs
                .preview_out
                .as_ref()
                .map(|o| PreviewSender::new(o.clone(), size, drawer, sh.alive.clone())),
        }
    }

    /// The compositor's GPU failed: no more pictures there.
    #[cfg(feature = "gpu")]
    pub(super) fn gpu_gone(&mut self) {
        if let Some(p) = self.pictures.as_mut() {
            p.gpu = false;
        }
    }

    /// This frame's preview picture (`black` for an empty bus) handed to its thread, and
    /// `span`'s samples of `sound`'s (an input's) sent to `po`, the picture stamped `stamps` and
    /// the sound by its own age ([`sound_age`](Self::sound_age)). No picture while nothing takes
    /// them, but for the very first: one on the GPU was read back every frame for nobody.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn frame(
        &mut self,
        po: &Output,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        black: &Arc<Frame>,
        span: &Span,
        sound: Option<u32>,
        stamps: (i64, i64),
    ) {
        if let Some(p) = self.pictures.as_mut() {
            // (As it came: whatever it needs is done on the thread.)
            let pic = || {
                s.preview
                    .and_then(|i| inputs.get(&i))
                    .and_then(|slot| shown(slot))
                    .unwrap_or_else(|| black.clone())
            };
            p.frame(po.pictures_taken(), pic, stamps, &sh.outs.preview_dropped);
        }
        // Its input's own sound with it, while anyone receives it (§S.25).
        let want: Vec<(u32, u32)> = sound
            .filter(|_| po.receivers() > 0)
            .and_then(|i| Some((i, inputs.get(&i)?)))
            .map(|(i, slot)| (i, sound_latency_ms(slot)))
            .into_iter()
            .collect();
        if want != self.from {
            self.place = Place::default();
            self.lags.clear();
        }
        follow(
            &sh.sound.preview_mixer,
            inputs,
            |sl| &sl.sound.preview_lane,
            want,
            &mut self.from,
        );
        if self.from.is_empty() {
            return;
        }
        let slot = self.from.first().and_then(|(id, _)| inputs.get(id));
        let (skip, off) = slot.map_or((span.plain(), 0), |slot| self.sound_age(slot, span));
        let mut buf = vec![0f32; span.n * 2];
        take_span(&sh.sound.preview_mixer, &mut buf, 2, span, skip);
        let block = AudioBlock::new(
            sh.rate(),
            (0..2)
                .map(|c| buf.iter().skip(c).step_by(2).copied().collect())
                .collect(),
        );
        // (On its own, never with the picture: one its thread can't take loses no sound.)
        let opts = idn_open_protocol::api::AudioOptions {
            timecode: Some(stamps.0 + off),
            timestamp: Some(stamps.1 + off),
            ..Default::default()
        };
        let _ = po.send_audio(block, opts);
    }

    /// How `slot`'s lane is brought to `span`'s first sample, and how far from the preview's
    /// picture that belongs, 100 ns: by the input's own lag, as the program's sound by its. (It
    /// had its picture's stamp, though it waited in its lane for 30 to 40 ms at 30 a second:
    /// receivers that go by the stamps played it that much late.)
    pub(super) fn sound_age(&mut self, slot: &Slot, span: &Span) -> (Skip, i64) {
        let front = {
            let lane = slot.sound.preview_lane.lock_ok();
            lane.as_ref().and_then(|(lane, latency_ms, tail)| {
                Some((lane_front(lane, (*tail)?), *latency_ms))
            })
        };
        if span.extra == 0 {
            let picture = slot.sound.picture_ts.load(Ordering::Relaxed);
            let lag = front.and_then(|(at, latency_ms)| lag_of(at, latency_ms, picture));
            self.lags.add(picture, lag);
        }
        let skip = self.place.step(front.map(|f| f.0), span);
        let lag = self.lags.middle().unwrap_or(0);
        (skip, lag - input_lined_up(slot).stamp() - span.early())
    }
}

/// What the preview's thread is given.
enum PreviewJob {
    Picture {
        /// The input's newest picture, as it came.
        pic: Arc<Frame>,
        /// (Timecode, timestamp.)
        stamps: (i64, i64),
        /// The first since the start or a rest.
        first: bool,
        /// The compositor's GPU still works.
        gpu: bool,
    },
    /// Nothing takes its pictures any more: what is kept of the last one let go, so it can
    /// never be sent in a newer one's place.
    Rest,
}

/// The thread making and sending the preview's pictures; ends when this is dropped.
struct PreviewSender {
    tx: std::sync::mpsc::SyncSender<PreviewJob>,
    /// The first picture has been handed over.
    begun: bool,
    /// It has been told that nothing takes its pictures.
    resting: bool,
    /// Its pictures may be made on the compositor's GPU.
    gpu: bool,
}

impl PreviewSender {
    fn over(tx: std::sync::mpsc::SyncSender<PreviewJob>) -> PreviewSender {
        PreviewSender {
            tx,
            begun: false,
            resting: false,
            gpu: true,
        }
    }

    /// (`alive` is let go once its thread has let go of `out`.)
    fn new(
        out: Arc<Output>,
        size: (usize, usize),
        drawer: SceneDrawer,
        alive: Alive,
    ) -> PreviewSender {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PreviewJob>(1);
        let maker = PreviewMaker::new(out, size, drawer);
        let spawned = std::thread::Builder::new()
            .name("idn-switcher-pv".into())
            .spawn(move || {
                // (Let go in the other order: the jobs and the output first.)
                let (_alive, mut maker, rx) = (alive, maker, rx);
                let work = || {
                    for job in &rx {
                        maker.job(job);
                    }
                };
                // (Started again after a panic, as a mix's sender is. It ends with its jobs.)
                idn_common::heartbeat::keep_running(
                    "the preview's sender",
                    &AtomicBool::new(false),
                    &idn_common::heartbeat::Heartbeat::new(),
                    work,
                );
            });
        if let Err(e) = spawned {
            idn_open_protocol::log::log(&format!(
                "switcher: the preview's sender didn't start ({e})"
            ));
        }
        PreviewSender::over(tx)
    }

    /// This frame's picture `pic` handed over while something takes them (`taken`) or it is
    /// the very first (what is made once for a size is then ready before a receiver comes);
    /// dropped and counted in `dropped` while the one before is still being made: the frame
    /// clock never waits for it.
    fn frame(
        &mut self,
        taken: bool,
        pic: impl FnOnce() -> Arc<Frame>,
        stamps: (i64, i64),
        dropped: &AtomicU64,
    ) {
        if self.begun && !taken {
            // (Told again at the next frame if it is busy now.)
            self.resting = self.resting || self.tx.try_send(PreviewJob::Rest).is_ok();
            return;
        }
        let job = PreviewJob::Picture {
            pic: pic(),
            stamps,
            first: self.resting || !self.begun,
            gpu: self.gpu,
        };
        if self.tx.try_send(job).is_ok() {
            (self.begun, self.resting) = (true, false);
        } else {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The preview's last picture and what was made of it, sent again as it is until the next
/// (a still source's, or a 30p camera's every other frame at 60p).
struct Made {
    raw: Arc<Frame>,
    /// Its samples at the program's size in 4:2:2, once made or read back.
    planes: Option<Arc<Vec<Plane>>>,
    /// It has been given to the GPU to draw (once, whatever came of it).
    #[cfg(feature = "gpu")]
    drawn: bool,
    /// It on the GPU, at the program's size in 4:2:2.
    #[cfg(feature = "gpu")]
    there: Option<Arc<Frame>>,
}

/// Makes and sends the preview's pictures (on its thread).
struct PreviewMaker {
    out: Arc<Output>,
    size: (usize, usize),
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    drawer: SceneDrawer,
    made: Option<Made>,
    /// What its pictures on the GPU are read back through.
    #[cfg(feature = "gpu")]
    reads: MixReads,
}

impl PreviewMaker {
    fn new(out: Arc<Output>, size: (usize, usize), drawer: SceneDrawer) -> PreviewMaker {
        PreviewMaker {
            out,
            size,
            drawer,
            made: None,
            #[cfg(feature = "gpu")]
            reads: MixReads::default(),
        }
    }

    fn job(&mut self, job: PreviewJob) {
        match job {
            PreviewJob::Rest => {
                self.made = None;
                // (Its last picture read stands in for one that can't be: not an old one.)
                #[cfg(feature = "gpu")]
                {
                    self.reads = MixReads::default();
                }
            }
            PreviewJob::Picture {
                pic,
                stamps,
                first,
                gpu,
            } => {
                #[cfg(feature = "gpu")]
                if !gpu && self.drawer.on_gpu() {
                    self.drawer.gpu = None;
                    self.made = None;
                }
                #[cfg(not(feature = "gpu"))]
                let _ = gpu;
                self.picture(pic, stamps, first);
                #[cfg(feature = "gpu")]
                self.reads.let_go_unused();
            }
        }
    }

    /// `raw` sent: from the GPU where it can be, else from memory, fitted here.
    fn picture(&mut self, raw: Arc<Frame>, stamps: (i64, i64), first: bool) {
        let (w, h) = self.size;
        let mut made = match self.made.take() {
            Some(m) if Arc::ptr_eq(&m.raw, &raw) => m,
            _ => Made {
                // (Its own planes, shared, where they are as sent.)
                planes: Some(&raw)
                    .filter(|r| (r.width, r.height) == (w, h))
                    .and_then(|r| r.planes_shared(Some(S422))),
                #[cfg(feature = "gpu")]
                drawn: false,
                #[cfg(feature = "gpu")]
                there: None,
                raw,
            },
        };
        #[cfg(feature = "gpu")]
        let sent = self.send_from_gpu(&mut made, stamps, first);
        #[cfg(not(feature = "gpu"))]
        let sent = {
            let _ = first;
            false
        };
        if !sent {
            let raw = &made.raw;
            let planes = made
                .planes
                .get_or_insert_with(|| raw.fitted_as(w, h, S422).into_shared_planes());
            let _ = self
                .out
                .send_planes(stamped(planes.clone(), self.size, stamps));
        }
        self.made = Some(made);
    }

    /// `made` sent from the GPU: with its samples read back while something wants them (and
    /// for the `first`: a receiver just come isn't counted there before its first frame),
    /// else its sizes only. `false` where it isn't on the GPU: no GPU, a picture with alpha
    /// or too large for it, or one in memory that nothing takes there.
    #[cfg(feature = "gpu")]
    fn send_from_gpu(&mut self, made: &mut Made, stamps: (i64, i64), first: bool) -> bool {
        if !made.drawn
            && self.drawer.on_gpu()
            && made.raw.a.is_none()
            && (made.planes.is_none() || self.out.wants_gpu_pictures())
        {
            made.drawn = true;
            self.draw(made);
        }
        let Some((f, g)) = made.there.as_ref().and_then(|f| Some((f, f.gpu.as_ref()?))) else {
            return false;
        };
        if made.planes.is_none() && (first || self.out.samples_wanted()) {
            made.planes = Some(read_kept(f, &self.reads).into_shared_planes());
        }
        let (buffer, from) = (&g.picture.buffer, &g.picture.planes);
        let _ = match &made.planes {
            Some(p) => {
                let pf = stamped(p.clone(), self.size, stamps);
                self.out.send_planes_gpu(pf, buffer, from)
            }
            None => {
                let sizes = from
                    .iter()
                    .map(|p| Plane {
                        width: p.width as usize,
                        height: p.height as usize,
                        data: Vec::new(),
                    })
                    .collect();
                let pf = stamped(Arc::new(sizes), self.size, stamps);
                self.out.send_planes_gpu_sizes(pf, buffer, from)
            }
        };
        true
    }

    /// `made` at the program's size on the GPU: as it is there already, else drawn (fitted,
    /// a camera's coefficients reconstructed, one in memory put up). Drawn on the CPU when
    /// the GPU couldn't: its samples then.
    #[cfg(feature = "gpu")]
    fn draw(&mut self, made: &mut Made) {
        let (w, h) = self.size;
        if let Some(g) = &made.raw.gpu
            && laid_out_as_sent(&g.picture.planes, self.size)
        {
            made.there = Some(made.raw.clone());
            return;
        }
        self.drawer.keep = true;
        let f = self.drawer.fitted(&made.raw, w, h);
        self.drawer.keep = false;
        match f {
            Some(f) if f.gpu.is_some() => made.there = Some(f),
            Some(f) if made.planes.is_none() => made.planes = f.planes_shared(Some(S422)),
            _ => {}
        }
    }
}

/// Whether a picture's planes on the GPU are those of a 4:2:2 one of `w` × `h`, in whole
/// words: sent from there with no drawing.
#[cfg(feature = "gpu")]
fn laid_out_as_sent(at: &[idn_open_protocol::gpu::PlaneAt], (w, h): (usize, usize)) -> bool {
    let cw = Frame::chroma_width(w);
    at.len() == 3
        && at.iter().zip([w, cw, cw]).all(|(p, pw)| {
            (p.width as usize, p.height as usize) == (pw, h)
                && p.offset.is_multiple_of(4)
                && p.row_bytes.is_multiple_of(4)
        })
}

/// `planes` as a picture of `size` to send, stamped (timecode, timestamp).
fn stamped(planes: Arc<Vec<Plane>>, (w, h): (usize, usize), stamps: (i64, i64)) -> PlanarFrame {
    let mut pf = planar(planes, w, h);
    (pf.timecode, pf.timestamp) = (Some(stamps.0), Some(stamps.1));
    pf
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str) -> Arc<Output> {
        let publisher = Publisher::new(PublisherConfig {
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        Arc::new(Output::new(&publisher, OutputConfig::new(name)).unwrap())
    }

    /// The planes each picture sent by `out` had, from now on.
    fn sent(
        out: &Output,
    ) -> (
        idn_open_protocol::api::Tap,
        std::sync::mpsc::Receiver<Arc<Vec<Plane>>>,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let tap = out.tap(move |f| {
            let _ = tx.lock_ok().send(f.planes.clone());
        });
        (tap, rx)
    }

    fn picture(pic: &Arc<Frame>, first: bool) -> PreviewJob {
        PreviewJob::Picture {
            pic: pic.clone(),
            stamps: (1, 2),
            first,
            gpu: true,
        }
    }

    /// The frame clock never waits for the preview: a picture its busy thread can't take is
    /// dropped and counted, and the next is still the first; at rest it is told once, and
    /// the next picture taken is the newest, marked as the first.
    #[test]
    fn the_frame_clock_never_waits_for_the_preview() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut p = PreviewSender::over(tx);
        let dropped = AtomicU64::new(0);
        let pics: Vec<Arc<Frame>> = (0..4).map(|_| Arc::new(Frame::black(16, 16))).collect();
        let is = |job: PreviewJob, of: usize, is_first: bool| match job {
            PreviewJob::Picture { pic, first, .. } => {
                Arc::ptr_eq(&pic, &pics[of]) && first == is_first
            }
            PreviewJob::Rest => false,
        };
        // The very first with nothing taking it; then none.
        p.frame(false, || pics[0].clone(), (0, 0), &dropped);
        assert!(is(rx.try_recv().unwrap(), 0, true));
        for _ in 0..3 {
            p.frame(false, || panic!("made for nobody"), (0, 0), &dropped);
        }
        assert!(matches!(rx.try_recv(), Ok(PreviewJob::Rest)));
        assert!(rx.try_recv().is_err(), "told once");
        // Taken again: that moment's picture, the first; the thread busy, the next go.
        p.frame(true, || pics[1].clone(), (0, 0), &dropped);
        p.frame(true, || pics[2].clone(), (0, 0), &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert!(is(rx.try_recv().unwrap(), 1, true));
        p.frame(true, || pics[3].clone(), (0, 0), &dropped);
        assert!(is(rx.try_recv().unwrap(), 3, false));
        // Busy as it comes to rest: told as soon as it can be, no picture counted.
        p.frame(true, || pics[0].clone(), (0, 0), &dropped);
        p.frame(false, || panic!("made for nobody"), (0, 0), &dropped);
        assert!(is(rx.try_recv().unwrap(), 0, false));
        p.frame(false, || panic!("made for nobody"), (0, 0), &dropped);
        assert!(matches!(rx.try_recv(), Ok(PreviewJob::Rest)));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    /// Without a GPU: a picture of the program's size sent as it is, one of another size
    /// fitted once and sent again while it is shown; nothing kept over a rest.
    #[test]
    fn without_a_gpu_pictures_go_from_memory() {
        let out = output("Preview CPU");
        let (_tap, rx) = sent(&out);
        let mut m = PreviewMaker::new(out, (64, 36), SceneDrawer::default());
        let whole = Arc::new(crate::frame::varied(64, 36, 1, false));
        m.job(picture(&whole, true));
        let got = rx.try_recv().unwrap();
        assert!(Arc::ptr_eq(&got, &whole.planes_shared(None).unwrap()));
        let other = Arc::new(crate::frame::varied(40, 36, 2, false));
        m.job(picture(&other, false));
        m.job(picture(&other, false));
        let (a, b) = (rx.try_recv().unwrap(), rx.try_recv().unwrap());
        assert!(Arc::ptr_eq(&a, &b), "fitted once");
        assert!(*a == *other.fitted(64, 36).into_shared_planes());
        m.job(PreviewJob::Rest);
        assert!(m.made.is_none());
    }

    /// Only whole 4:2:2 pictures of the program's size are sent from where they are.
    #[cfg(feature = "gpu")]
    #[test]
    fn what_is_sent_from_the_gpu_as_it_is() {
        use idn_open_protocol::gpu::PlaneAt;
        let at = |sizes: &[(u32, u32)], row_bytes: u32| -> Vec<PlaneAt> {
            sizes
                .iter()
                .map(|&(width, height)| PlaneAt {
                    offset: 0,
                    row_bytes,
                    width,
                    height,
                })
                .collect()
        };
        let whole = [(64, 36), (32, 36), (32, 36)];
        let size = (64, 36);
        assert!(laid_out_as_sent(&at(&whole, 64), size));
        assert!(!laid_out_as_sent(&at(&whole, 66), size), "not whole words");
        assert!(!laid_out_as_sent(&at(&whole, 64), (128, 72)));
        let s420 = [(64, 36), (32, 18), (32, 18)];
        assert!(!laid_out_as_sent(&at(&s420, 64), size), "4:2:0");
        let alpha = [(64, 36), (32, 36), (32, 36), (64, 36)];
        assert!(!laid_out_as_sent(&at(&alpha, 64), size), "with alpha");
    }

    /// On the GPU: a picture fitted there is read back for what wants its samples, as the
    /// CPU fits it (within a step or two), once while it is shown; the GPU gone, the next go
    /// from memory.
    #[cfg(feature = "gpu")]
    #[test]
    fn on_the_gpu_a_picture_is_as_the_cpus() {
        let g = match crate::gpu::Gpu::new(64, 36) {
            Ok(g) => g,
            Err(e) => {
                idn_common::testing::skip("gpu", e);
                return;
            }
        };
        let out = output("Preview GPU");
        out.use_gpu(Some(g.hand_in()));
        let (_tap, rx) = sent(&out);
        let drawer = SceneDrawer {
            gpu: Some(g.scene_drawer()),
            ..SceneDrawer::default()
        };
        let mut m = PreviewMaker::new(out, (64, 36), drawer);
        let pic = Arc::new(crate::frame::varied(40, 36, 2, true));
        m.job(picture(&pic, true));
        m.job(picture(&pic, false));
        assert!(m.made.as_ref().is_some_and(|m| m.there.is_some()));
        let (a, b) = (rx.try_recv().unwrap(), rx.try_recv().unwrap());
        assert!(Arc::ptr_eq(&a, &b), "read back once");
        let want = pic.fitted(64, 36).into_shared_planes();
        for (p, q) in a.iter().zip(want.iter()) {
            assert_eq!((p.width, p.height), (q.width, q.height));
            let most = p
                .data
                .iter()
                .zip(&q.data)
                .map(|(x, y)| x.abs_diff(*y))
                .max();
            assert!(most.is_some_and(|d| d <= 2), "{most:?}");
        }
        m.job(PreviewJob::Picture {
            pic,
            stamps: (1, 2),
            first: false,
            gpu: false,
        });
        assert!(m.made.as_ref().is_some_and(|m| m.there.is_none()));
        assert!(*rx.try_recv().unwrap() == *want);
    }
}
