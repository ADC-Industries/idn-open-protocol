//! A receiver's SpeedHQ made into pictures that stay on the GPU (the switcher's inputs,
//! the display): by the GPU's inverse DCT or the CPU's own decoder, whichever measures
//! better on this machine for the pictures' size and rate, with the GPU's failures handled
//! as everywhere ([`OrCpu`]).
//!
//! The first time a machine sees a size and rate, both ways make the stream's own pictures
//! for a moment, the GPU first (`idn_open_protocol::choose`); the better one is kept in the
//! state folder ([`FILE`]) and used from the first picture on after that, for every stream
//! like it. It is measured again only when the GPU falls behind. `IDN_SHQ_DECODE=gpu` or
//! `cpu` fixes the way.

use crate::way::{Mode, Prefer};
use crate::{Gpu, OrCpu, Reconstructor};
use idn_common::sync::LockOk as _;
use idn_open_protocol::choose::{Candidate as _, Choice};
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::input::VideoIn;
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::CoefPicture;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The share of the CPU decoder's CPU the GPU must save: less than none. The CPU's
/// pictures still have to go up to the GPU after they are decoded, which is not in their
/// figure, and the CPU has other work waiting: it takes over only when clearly cheaper.
const MUST_SAVE: f64 = -0.25;

/// Where the ways measured best are kept, in the state folder: a line for each, `v1 fourcc
/// WxH Nfps GPU gpu|cpu`, with `16bit` before the GPU for pictures made in 16 bits.
const FILE: &str = "shq-decode.txt";

/// A SpeedHQ picture that came, as its header and the input say.
#[derive(Debug, Clone, Copy)]
pub struct Came {
    pub fourcc: [u8; 4],
    pub size: (u32, u32),
    /// Pictures a second, as a fraction.
    pub rate: (u32, u32),
    /// What its samples are made in. 16 bits cost each way something else: measured, and
    /// kept, apart.
    pub depth: Depth,
    /// The CPU time its decoding took in the input (`VideoIn::decode_cpu`).
    pub cpu: Duration,
    /// Since it arrived.
    pub held: Duration,
}

impl Came {
    /// `v`, if it is SpeedHQ decoded here: as coefficients or by the input's own decoder.
    /// (`None` for one handed over on the GPU and for compressed video.)
    pub fn of(v: &VideoIn) -> Option<Came> {
        (v.picture.coefficients.is_some() || !v.decode_cpu.is_zero()).then(|| Came {
            fourcc: v.header.fourcc,
            size: (v.picture.width as u32, v.picture.height as u32),
            rate: (v.header.frame_rate_n, v.header.frame_rate_d),
            depth: depth_of(v),
            cpu: v.decode_cpu,
            held: v.received.elapsed(),
        })
    }

    /// Its frame period, seconds.
    fn period(&self) -> f64 {
        self.rate.1.max(1) as f64 / self.rate.0.max(1) as f64
    }

    /// What its way is kept under, on the GPU `gpu`.
    fn key(&self, gpu: &str) -> String {
        let deep = match self.depth {
            Depth::Eight => "",
            Depth::Sixteen => "16bit ",
        };
        format!(
            "v1 {} {}x{} {:.0}fps {deep}{gpu}",
            String::from_utf8_lossy(&self.fourcc),
            self.size.0,
            self.size.1,
            1.0 / self.period()
        )
    }

    /// Its format for [`Choice`], which only tells formats apart: one made in 16 bits is
    /// another than the same in 8 (its fourcc in small letters).
    fn format(&self) -> ([u8; 4], u32, u32) {
        let mut fourcc = self.fourcc;
        if self.depth == Depth::Sixteen {
            fourcc.make_ascii_lowercase();
        }
        (fourcc, self.size.0, self.size.1)
    }
}

/// What the samples of `v` are made in: as asked for with its coefficients, or as the input
/// decoded them. (An input asked for `precise` gives an 8-bit source's samples in 16 bits too,
/// but its coefficients for 8: both are one format, or the two ways would never be compared.)
fn depth_of(v: &VideoIn) -> Depth {
    if let Some(c) = &v.picture.coefficients {
        return c.depth;
    }
    let above_8 = v.color.bits > 8 || v.color.transfer.starts_with("bt_2100");
    if above_8 && v.picture.precise.is_some() {
        Depth::Sixteen
    } else {
        Depth::Eight
    }
}

/// What the program does after a picture.
#[derive(Debug, Default, PartialEq)]
pub struct Told {
    /// Ask the input for coefficients, or for samples, from now on
    /// (`Input::set_coefficients`).
    pub coefficients: Option<bool>,
    /// Lines for the log.
    pub lines: Vec<String>,
}

/// How a picture was made here.
#[derive(Debug, Clone, Copy)]
struct Made {
    /// On the GPU (else it was more than the GPU takes, or the GPU failed).
    on_gpu: bool,
    /// This thread's CPU time for it.
    cpu: Duration,
    /// The GPU was still busy with the picture before as this one came.
    behind: bool,
}

/// A receiver's SpeedHQ decode.
pub struct Decode {
    recon: OrCpu,
    way: Way,
    made: Option<Made>,
}

impl Decode {
    /// On `recon` where the input was asked for coefficients; `None`: every picture on the
    /// CPU, as the input decodes it.
    pub fn new(recon: Option<Reconstructor>) -> Decode {
        let prefer = Prefer::from_setting(idn_common::switches::value("IDN_SHQ_DECODE").as_deref());
        let (gpu, id) = match &recon {
            Some(r) => (Some(r.precision()), r.gpu().id()),
            None => (None, String::new()),
        };
        // (One arithmetic, the device's: another one's shader would be made in the middle
        // of the stream.)
        let mut ways: Vec<Mode> = gpu.map(Mode::Gpu).into_iter().collect();
        if ways.is_empty() || prefer != Prefer::Gpu {
            ways.push(Mode::Cpu);
        }
        if prefer == Prefer::Cpu {
            ways = vec![Mode::Cpu];
        }
        Decode {
            way: Way::new(ways, recon.is_some(), id),
            recon: OrCpu::new(recon),
            made: None,
        }
    }

    /// On a device the program already has.
    pub fn adopt(hand: &GpuHandIn) -> Decode {
        let gpu = Gpu::adopt(hand.device.clone(), hand.queue.clone());
        Decode::new(Some(Reconstructor::new(Arc::new(gpu))))
    }

    /// The way pictures are made now, for the state.
    pub fn on_gpu(&self) -> bool {
        self.recon.on_gpu() && self.way.choice.mode.on_gpu()
    }

    /// The picture made and left on the GPU, in 8 or 16 bits as its
    /// [`depth`](CoefPicture::depth) asks (see [`GpuPicture::desc`]); `None`: this one is the
    /// CPU's.
    pub fn make(&mut self, c: &Arc<CoefPicture>) -> Option<GpuPicture> {
        let behind = self.recon.last_done() == Some(false);
        let t0 = idn_open_protocol::thread_cpu_time();
        let out = self.recon.reconstruct_gpu(c);
        self.made = Some(Made {
            on_gpu: out.is_some(),
            cpu: idn_open_protocol::thread_cpu_time().saturating_sub(t0),
            behind,
        });
        out
    }

    /// After each SpeedHQ picture, made by [`make`](Self::make) or decoded by the input:
    /// what to do from now on. Waits for nothing.
    pub fn after(&mut self, came: &Came) -> Told {
        let made = self.made.take();
        let mut lines = Vec::new();
        if let Some(n) = self.recon.take_note() {
            lines.push(n.line());
            if n.gpu_gone() {
                self.way.choice.gpu_failed();
            }
        }
        if self.recon.try_again() {
            self.way.gpu_back();
        }
        let line = if self.recon.failed() {
            None
        } else {
            let (line, keep) = self.way.picture(came, made, known);
            if let Some((key, gpu)) = keep {
                remember(key, gpu);
            }
            line
        };
        lines.extend(line);
        Told {
            coefficients: self.way.asks(),
            lines,
        }
    }
}

/// A picture's format ([`Came::format`]) and its rate.
type Format = (([u8; 4], u32, u32), (u32, u32));

/// The choice between the ways, without a device.
struct Way {
    choice: Choice<Mode>,
    /// The GPU as the ways kept are told apart by.
    gpu: String,
    /// What the last picture was: its format as the choice has it, and its rate.
    format: Option<Format>,
    /// The input gives coefficients, as last asked.
    asked: bool,
}

impl Way {
    fn new(ways: Vec<Mode>, asked: bool, gpu: String) -> Way {
        let mut choice = Choice::new(ways, MUST_SAVE, "SpeedHQ made into pictures by");
        // (Once for a machine: a stream on air isn't measured again and again.)
        choice.again = None;
        Way {
            choice,
            gpu,
            format: None,
            asked,
        }
    }

    /// The GPU is tried again after a failure.
    fn gpu_back(&mut self) {
        self.choice.gpu_back();
        self.format = None;
    }

    /// What to ask the input for from now on, when it isn't what was asked last.
    fn asks(&mut self) -> Option<bool> {
        let want = self.choice.mode.on_gpu();
        (std::mem::replace(&mut self.asked, want) != want).then_some(want)
    }

    /// A picture that `came`, `made` here or (`None`) decoded by the input, for the choice;
    /// `known` gives the way kept for its key. The decision's line for the log, and the way
    /// to keep (the GPU's or not) with its key.
    fn picture(
        &mut self,
        came: &Came,
        made: Option<Made>,
        known: impl Fn(&str) -> Option<bool>,
    ) -> (Option<String>, Option<(String, bool)>) {
        let format = came.format();
        let whole = Some((format, came.rate));
        if self.format != whole {
            self.format = whole;
            if let Some(gpu) = known(&came.key(&self.gpu)) {
                let gpus = self.choice.first_on_gpu();
                let mode = if gpu { gpus } else { Some(Mode::Cpu) };
                if let Some(m) = mode {
                    self.choice.known(format, m);
                }
                return (None, None);
            }
        }
        // More than the GPU takes: the CPU's for as long as they are so (every core of it,
        // not this thread alone), and nothing learned about this size.
        if made.is_some_and(|m| !m.on_gpu) {
            self.choice.known(format, Mode::Cpu);
            return (None, None);
        }
        let (by, cpu, gpu_secs) = match made {
            // (What the GPU took isn't known without waiting for it: only whether it was
            // done by the time the next one came.)
            Some(m) => (
                self.choice.first_on_gpu().unwrap_or(Mode::Cpu),
                came.cpu + m.cpu,
                Some(if m.behind { came.period() } else { 0.0 }),
            ),
            None => (Mode::Cpu, came.cpu, None),
        };
        let held = came.held.as_secs_f32() * 1e3;
        let step = self
            .choice
            .picture(format, by, cpu, gpu_secs, held, came.period());
        let keep = step
            .log
            .is_some()
            .then(|| (came.key(&self.gpu), self.choice.mode.on_gpu()));
        (step.log, keep)
    }
}

/// The ways kept, as this process knows them (read once).
static KNOWN: Mutex<Option<BTreeMap<String, bool>>> = Mutex::new(None);

/// The way kept for `key`: the GPU's (`true`), the CPU's, or none yet.
fn known(key: &str) -> Option<bool> {
    let mut k = KNOWN.lock_ok();
    k.get_or_insert_with(read).get(key).copied()
}

/// The ways in the file.
fn read() -> BTreeMap<String, bool> {
    let path = idn_common::paths::state_dir_or_temp().join(FILE);
    parse(&std::fs::read_to_string(path).unwrap_or_default())
}

/// The ways in the file's `text`; a line that isn't one is left out.
fn parse(text: &str) -> BTreeMap<String, bool> {
    text.lines()
        .filter_map(|l| {
            let (key, way) = l.trim().rsplit_once(' ')?;
            let gpu = match way {
                "gpu" => true,
                "cpu" => false,
                _ => return None,
            };
            key.starts_with("v1 ").then(|| (key.to_owned(), gpu))
        })
        .collect()
}

/// The file's text for `ways`.
fn text(ways: &BTreeMap<String, bool>) -> String {
    ways.iter()
        .map(|(k, gpu)| format!("{k} {}\n", if *gpu { "gpu" } else { "cpu" }))
        .collect()
}

/// Keeps the way measured best for `key`: here at once, in the file from a thread of its
/// own (a busy disk takes seconds, and this one has pictures to make).
fn remember(key: String, gpu: bool) {
    KNOWN
        .lock_ok()
        .get_or_insert_with(read)
        .insert(key.clone(), gpu);
    let saved = std::thread::Builder::new()
        .name("idn-shq-memory".into())
        .spawn(move || {
            static ONE: Mutex<()> = Mutex::new(());
            let _one = ONE.lock_ok();
            // (What other programs wrote meanwhile stays.)
            let mut ways = read();
            if ways.insert(key, gpu) != Some(gpu) {
                let path = idn_common::paths::state_dir_or_temp().join(FILE);
                let _ = idn_common::fsutil::write_atomic(&path, text(&ways).as_bytes());
            }
        });
    if let Err(e) = saved {
        // (Measured again the next time: nothing is lost but that.)
        idn_open_protocol::log::log(&format!("SpeedHQ: its decoder isn't remembered: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::idct::Precision;

    const GPU: Mode = Mode::Gpu(Precision::F64);

    fn way(ways: Vec<Mode>) -> Way {
        let mut w = Way::new(ways, true, "card".into());
        w.choice.min_trial = Duration::ZERO;
        w
    }

    fn came(width: u32, cpu_ms: u64) -> Came {
        Came {
            fourcc: *b"SHQ2",
            size: (width, 1080),
            rate: (30000, 1001),
            depth: Depth::Eight,
            cpu: Duration::from_millis(cpu_ms),
            held: Duration::from_millis(3),
        }
    }

    fn made(behind: bool) -> Option<Made> {
        Some(Made {
            on_gpu: true,
            cpu: Duration::from_millis(1),
            behind,
        })
    }

    /// Feeds `n` pictures as an input gives them, in the way asked for last: `gpu` and
    /// `cpu` are what each costs (ms). The lines said and the ways to keep.
    fn run(
        w: &mut Way,
        n: usize,
        (gpu, cpu, behind): (u64, u64, bool),
    ) -> (Vec<String>, Vec<(String, bool)>) {
        let (mut lines, mut kept) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let (line, keep) = if w.asked {
                w.picture(&came(1920, gpu), made(behind), |_| None)
            } else {
                w.picture(&came(1920, cpu), None, |_| None)
            };
            lines.extend(line);
            kept.extend(keep);
            w.asks();
        }
        (lines, kept)
    }

    #[test]
    fn the_first_stream_measures_both_and_keeps_the_better() {
        for (cost, gpu) in [
            // The GPU at a little more CPU: its pictures are there already.
            ((9, 10, false), true),
            ((11, 10, false), true),
            // Clearly dearer, or behind: the CPU.
            ((20, 10, false), false),
            ((2, 10, true), false),
        ] {
            let mut w = way(vec![GPU, Mode::Cpu]);
            let (lines, kept) = run(&mut w, 200, cost);
            assert_eq!(lines.len(), 1, "{cost:?}: {lines:?}");
            assert_eq!(kept, [("v1 SHQ2 1920x1080 30fps card".into(), gpu)]);
            assert_eq!((w.choice.mode.on_gpu(), w.asked), (gpu, gpu), "{cost:?}");
        }
    }

    /// A way kept from before is used at once and not measured, until the GPU falls
    /// behind.
    #[test]
    fn a_known_way_is_used_from_the_first_picture() {
        let mut w = way(vec![GPU, Mode::Cpu]);
        assert_eq!(
            w.picture(&came(1920, 5), made(false), |_| Some(false)),
            (None, None)
        );
        assert_eq!((w.asks(), w.asks()), (Some(false), None));
        assert_eq!(run(&mut w, 200, (5, 10, false)), (Vec::new(), Vec::new()));
        // Another size: known to be the GPU's.
        w.picture(&came(1280, 5), None, |_| Some(true));
        assert_eq!(w.asks(), Some(true));
        for _ in 0..200 {
            let got = w.picture(&came(1280, 5), made(false), |_| None);
            assert_eq!(got, (None, None));
        }
        for _ in 0..idn_open_protocol::choose::SLOW_RUN {
            w.picture(&came(1280, 5), made(true), |_| None);
        }
        assert!(w.choice.trying());
    }

    /// Pictures made in 16 bits are measured, and kept, apart from the same in 8.
    #[test]
    fn sixteen_bits_are_another_format() {
        let deep = Came {
            depth: Depth::Sixteen,
            ..came(1920, 5)
        };
        assert_eq!(came(1920, 5).key("card"), "v1 SHQ2 1920x1080 30fps card");
        assert_eq!(deep.key("card"), "v1 SHQ2 1920x1080 30fps 16bit card");
        let kept = BTreeMap::from([(deep.key("card"), false)]);
        assert_eq!(parse(&text(&kept)), kept);
        // The CPU's way for 16 bits, the GPU's for 8: each picture by its own.
        let known = |key: &str| Some(!key.contains("16bit"));
        let mut w = way(vec![GPU, Mode::Cpu]);
        w.picture(&came(1920, 5), made(false), known);
        assert_eq!(w.asks(), None);
        w.picture(&deep, made(false), known);
        assert_eq!(w.asks(), Some(false));
        w.picture(&came(1920, 5), None, known);
        assert_eq!(w.asks(), Some(true));
        assert!(!w.choice.trying());
    }

    /// Set to one way, nothing is tried: the CPU's is asked for at the first picture.
    #[test]
    fn a_way_that_is_set_is_the_only_one() {
        let mut w = way(vec![Mode::Cpu]);
        w.picture(&came(1920, 5), made(false), |_| Some(true));
        assert_eq!(w.asks(), Some(false));
        let mut w = way(vec![GPU]);
        assert_eq!(run(&mut w, 200, (50, 5, true)), (Vec::new(), Vec::new()));
        assert!(w.asked);
    }

    /// Pictures too large for the GPU are the CPU's, with nothing kept; the next size is
    /// tried on the GPU.
    #[test]
    fn a_picture_too_large_decides_nothing_for_others() {
        let mut w = way(vec![GPU, Mode::Cpu]);
        let large = Some(Made {
            on_gpu: false,
            cpu: Duration::from_millis(30),
            behind: false,
        });
        assert_eq!(w.picture(&came(7680, 5), large, |_| None), (None, None));
        assert_eq!(w.asks(), Some(false));
        for _ in 0..200 {
            assert_eq!(w.picture(&came(7680, 5), None, |_| None), (None, None));
        }
        w.picture(&came(1920, 5), None, |_| None);
        assert_eq!(w.asks(), Some(true));
    }

    /// Back after a failure, the GPU is asked for again: at once where it is known to be
    /// the better way.
    #[test]
    fn after_a_failure_the_gpu_is_asked_for_again() {
        let mut w = way(vec![GPU, Mode::Cpu]);
        w.picture(&came(1920, 5), made(false), |_| Some(true));
        assert_eq!(w.asks(), None);
        w.choice.gpu_failed();
        assert_eq!(w.asks(), Some(false));
        w.gpu_back();
        w.picture(&came(1920, 9), None, |_| Some(true));
        assert_eq!(w.asks(), Some(true));
        assert!(!w.choice.trying());
    }

    #[test]
    fn the_ways_kept_are_read_as_written() {
        let ways = BTreeMap::from([
            ("v1 SHQ2 1920x1080 30fps ab12".to_owned(), true),
            ("v1 SHQ0 3840x2160 60fps ab12".to_owned(), false),
        ]);
        assert_eq!(parse(&text(&ways)), ways);
        assert!(parse("v0 SHQ2 1x1 30fps x gpu\nv1 SHQ2 1x1 30fps x maybe\n\ngpu").is_empty());
    }
}
