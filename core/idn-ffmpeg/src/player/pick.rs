//! Which decoder plays a file's video: the network decoders' measured choice
//! (`idn_open_protocol::choose`), with the player's own start and pace.

use crate::Way;
use idn_open_protocol::choose::{AGAIN, Choice, MIN_TRIAL, SLOW_RUN};
use std::time::{Duration, Instant};

/// The player's decoder choice. The GPU first, measured against software on the file's
/// own pictures by the shared [`Choice`]: the network decoders' trials, thresholds and
/// log line ([`crate::GPU_MAY_COST_MORE`], [`crate::decoded_by`]).
///
/// The player's own: it may start on the way this machine measured before for such a
/// file (`memory.rs`). And a way decided or remembered is kept, not tried again every
/// [`AGAIN`] as a network stream's is (a trial shows on a playing file: a software trial
/// at 4K freezes its pictures for a GOP, and a trial back to the GPU sets up its context
/// on the player's thread, which held the sound up, lab 453-B). It is measured again
/// when it falls behind: [`SLOW_RUN`] pictures in a row that took a frame period or
/// more, at most once every [`AGAIN`] after a decision.
pub(super) struct Pick {
    choice: Choice<Way>,
    /// Both ways possible (automatic, with a GPU decoder that opened).
    measured: bool,
    /// The way in use was decided or remembered: kept and watched, not measured.
    kept: bool,
    /// While kept: pictures in a row that took a frame period or more.
    slow_run: u32,
    /// When the last round decided (`None`: none in this player yet).
    decided_at: Option<Instant>,
    /// The decision's log line starts with this (`h264 decoded by`).
    what: &'static str,
    /// A trial's shortest time ([`MIN_TRIAL`]; tests shorten it).
    min_trial: Duration,
}

/// What a picture told the choice.
#[derive(Debug, Default)]
pub(super) struct Picked {
    /// A line for the log (a decision, or a kept way measured again).
    pub(super) log: Option<String>,
    /// A round ended on this way (to remember for such files).
    pub(super) decided: Option<Way>,
}

impl Pick {
    /// Fixed on `way`: nothing measured.
    pub(super) fn fixed(way: Way, what: &'static str) -> Pick {
        Pick {
            choice: Choice::new(vec![way], -crate::GPU_MAY_COST_MORE, what),
            measured: false,
            kept: true,
            slow_run: 0,
            decided_at: None,
            what,
            min_trial: MIN_TRIAL,
        }
    }

    /// Both ways, measured from the first picture on, the GPU first.
    pub(super) fn measured(what: &'static str) -> Pick {
        let mut p = Pick::fixed(Way::Gpu, what);
        p.measured = true;
        p.kept = false;
        p.choice = p.round();
        p
    }

    /// Both ways, starting on `way` as this machine measured before: kept and watched.
    pub(super) fn remembered(way: Way, what: &'static str) -> Pick {
        let mut p = Pick::fixed(way, what);
        p.measured = true;
        p
    }

    /// A new round of the shared choice over both ways.
    fn round(&self) -> Choice<Way> {
        let mut c = Choice::new(
            vec![Way::Gpu, Way::Software],
            -crate::GPU_MAY_COST_MORE,
            self.what,
        );
        c.min_trial = self.min_trial;
        c
    }

    /// The way to decode in now (the player moves to it at the next keyframe).
    pub(super) fn mode(&self) -> Way {
        self.choice.mode
    }

    /// Software being measured against the GPU (a round under way): the GPU's decoder is
    /// kept, flushed, for the switch back.
    pub(super) fn measuring_software(&self) -> bool {
        self.measured && !self.kept && self.choice.mode == Way::Software
    }

    /// The GPU's decoder failed or won't open: software from now on, nothing measured.
    pub(super) fn gpu_failed(&mut self) {
        self.choice.gpu_failed();
        self.measured = false;
        self.kept = true;
    }

    /// A move that couldn't be made: `way` (the decoder still in use) from now on, nothing
    /// measured.
    pub(super) fn keep(&mut self, way: Way) {
        let min_trial = self.min_trial;
        *self = Pick::fixed(way, self.what);
        self.min_trial = min_trial;
    }

    /// A picture decoded by `done_by`, as the shared choice takes it: the stream's format
    /// (a fourcc, width, height), the process's CPU since the picture before, the work
    /// on it (seconds: decoding and its share of the downloads), its hold-back (ms: that
    /// work, or how late it came out if later) and the frame period (seconds).
    pub(super) fn picture(
        &mut self,
        format: ([u8; 4], u32, u32),
        done_by: Way,
        cpu: Duration,
        work: f64,
        hold_ms: f32,
        period: f64,
    ) -> Picked {
        let mut out = Picked::default();
        if !self.measured {
            return out;
        }
        if self.kept {
            let slow = done_by == self.choice.mode && hold_ms as f64 >= period * 1e3;
            self.slow_run = if slow { self.slow_run + 1 } else { 0 };
            let may = self.decided_at.is_none_or(|t| t.elapsed() >= AGAIN);
            if self.slow_run < SLOW_RUN || !may {
                return out;
            }
            out.log = Some(format!(
                "{} {}, as measured before, falls behind; measuring again",
                self.what, self.choice.mode
            ));
            self.slow_run = 0;
            self.kept = false;
            self.choice = self.round();
        }
        let gpu_secs = (done_by == Way::Gpu).then_some(work);
        let step = self
            .choice
            .picture(format, done_by, cpu, gpu_secs, hold_ms, period);
        if let Some(line) = step.log {
            // A round ended: the way decided is kept from here.
            self.kept = true;
            self.decided_at = Some(Instant::now());
            out.decided = Some(self.choice.mode);
            out.log = Some(line);
        }
        out
    }
}

/// The fourcc the choice tells a stream's format by: its codec's name, cut or padded to
/// four bytes.
pub(super) fn fourcc_of(name: &str) -> [u8; 4] {
    let mut f = [b' '; 4];
    for (d, s) in f.iter_mut().zip(name.bytes()) {
        *d = s;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    const FMT: ([u8; 4], u32, u32) = (*b"h264", 1920, 1080);
    const PERIOD: f64 = 1.0 / 30.0;

    fn quick(mut p: Pick) -> Pick {
        p.min_trial = Duration::ZERO;
        if !p.kept {
            p.choice = p.round();
        }
        p
    }

    /// Feeds `n` pictures as the player would (decoded the way the choice is in, the
    /// move at once), costing what `cost` says for each way: CPU ms, work ms, hold-back
    /// ms. Returns the log lines and the ways decided.
    fn run(
        p: &mut Pick,
        cost: impl Fn(Way) -> (f64, f64, f32),
        n: usize,
    ) -> (Vec<String>, Vec<Way>) {
        let (mut logs, mut decided) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let way = p.mode();
            let (cpu, work, hold) = cost(way);
            let r = p.picture(
                FMT,
                way,
                Duration::from_secs_f64(cpu / 1e3),
                work / 1e3,
                hold,
                PERIOD,
            );
            logs.extend(r.log);
            decided.extend(r.decided);
        }
        (logs, decided)
    }

    /// A round as the network decoders': the GPU first, software tried, the GPU kept
    /// when it costs no clearly more CPU; then kept, not measured again.
    #[test]
    fn a_round_decides_and_the_way_is_kept() {
        let mut p = quick(Pick::measured(crate::decoded_by("h264")));
        let mut seen_software = false;
        let mut logs = Vec::new();
        for _ in 0..400 {
            let way = p.mode();
            seen_software |= p.measuring_software();
            let (cpu, work, hold) = match way {
                Way::Gpu => (10.0, 6.0, 6.0),
                Way::Software => (20.0, 12.0, 12.0),
            };
            let r = p.picture(
                FMT,
                way,
                Duration::from_secs_f64(cpu / 1e3),
                work / 1e3,
                hold,
                PERIOD,
            );
            logs.extend(r.log);
        }
        assert!(seen_software, "software was measured");
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(
            logs[0].starts_with("h264 decoded by the GPU (less CPU"),
            "{}",
            logs[0]
        );
        assert_eq!(p.mode(), Way::Gpu);
        assert!(!p.measuring_software());
        // Kept: later pictures, cheap or not quite a period, start nothing.
        let (logs, _) = run(&mut p, |_| (10.0, 30.0, 30.0), 300);
        assert!(logs.is_empty(), "{logs:?}");
    }

    /// Software clearly cheaper: software kept, and said as the round's decision.
    #[test]
    fn software_kept_when_the_gpu_costs_clearly_more() {
        let mut p = quick(Pick::measured(crate::decoded_by("hevc")));
        let (logs, decided) = run(
            &mut p,
            |w| match w {
                Way::Gpu => (30.0, 8.0, 8.0),
                Way::Software => (10.0, 9.0, 9.0),
            },
            400,
        );
        assert_eq!(decided, [Way::Software], "{logs:?}");
        assert!(logs[0].contains("clearly more CPU"), "{}", logs[0]);
        assert_eq!(p.mode(), Way::Software);
    }

    /// A remembered way that falls behind (a run of slow pictures) is measured again, from
    /// the GPU; a run cut short is not; and right after a decision it is left alone.
    #[test]
    fn a_kept_way_that_falls_behind_is_measured_again() {
        let mut p = quick(Pick::remembered(Way::Software, crate::decoded_by("vp9")));
        assert!(!p.measuring_software(), "kept, not measured");
        let slow = |_: Way| -> (f64, f64, f32) { (10.0, 40.0, 40.0) };
        let (logs, _) = run(&mut p, slow, SLOW_RUN as usize - 1);
        assert!(logs.is_empty());
        run(&mut p, |_| (10.0, 5.0, 5.0), 1);
        let (logs, _) = run(&mut p, slow, SLOW_RUN as usize - 1);
        assert!(logs.is_empty(), "the run started again");
        let (logs, _) = run(&mut p, slow, 1);
        assert_eq!(logs.len(), 1);
        assert!(
            logs[0].contains("vp9 decoded by software, as measured before, falls behind"),
            "{}",
            logs[0]
        );
        assert_eq!(p.mode(), Way::Gpu, "the round starts on the GPU");
        // The round ends (the GPU keeps up here); behind again at once: kept, as a
        // decision is looked at again only after `AGAIN`.
        let (_, decided) = run(
            &mut p,
            |w| match w {
                Way::Gpu => (10.0, 6.0, 6.0),
                Way::Software => (20.0, 40.0, 40.0),
            },
            400,
        );
        assert_eq!(decided, [Way::Gpu]);
        let (logs, _) = run(&mut p, slow, 3 * SLOW_RUN as usize);
        assert!(logs.is_empty(), "{logs:?}");
    }

    /// Fixed (a set choice, no GPU decoder) or after the GPU failed: never measured.
    #[test]
    fn fixed_or_failed_is_never_measured() {
        let mut p = quick(Pick::fixed(Way::Software, crate::decoded_by("h264")));
        let (logs, _) = run(&mut p, |_| (10.0, 40.0, 40.0), 200);
        assert!(logs.is_empty());
        assert_eq!(p.mode(), Way::Software);
        let mut p = quick(Pick::measured(crate::decoded_by("h264")));
        p.gpu_failed();
        assert_eq!(p.mode(), Way::Software);
        let (logs, _) = run(&mut p, |_| (10.0, 40.0, 40.0), 200);
        assert!(logs.is_empty());
        let mut p = quick(Pick::measured(crate::decoded_by("h264")));
        p.keep(Way::Gpu);
        let (logs, _) = run(&mut p, |_| (10.0, 40.0, 40.0), 200);
        assert!(logs.is_empty());
        assert_eq!(p.mode(), Way::Gpu);
    }

    #[test]
    fn a_codec_name_as_a_fourcc() {
        assert_eq!(fourcc_of("h264"), *b"h264");
        assert_eq!(fourcc_of("vp9"), *b"vp9 ");
        assert_eq!(fourcc_of("mpeg2video"), *b"mpeg");
        assert_eq!(crate::decoded_by("prores"), "video decoded by");
    }
}
