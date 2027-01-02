//! How the GPU compositor mixes the program (spec/extensions/idn-switcher.md §S.9): on the
//! samples as they are coded, or in linear light (`gpu::Mixing`), chosen by the
//! switcher itself: linear where a trial at the start shows that this GPU keeps up with it.
//!
//! What a dissolve looks like never changes while anyone sees it: a change of the choice (the
//! setting, a GPU that turns out too slow) waits until nothing is on the program. The one
//! exception is a GPU that fails: the CPU goes on at once, and it mixes the samples only.
//!
//! This module is the choice alone (no engine state): the setting as [`MixingPrefs`], what the
//! trial found as [`Trial`], and [`Chooser`] keeps the mode from frame to frame.

use idn_open_protocol::color::linear::Shoulder;
use std::time::Duration;

/// The per-switcher setting (the `compositor_mixing` command's `setting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MixingSetting {
    /// Linear where the GPU keeps up with it, as measured (the default).
    #[default]
    Auto,
    /// Linear wherever the GPU can do it, however long it takes.
    Linear,
    /// On the coded samples always.
    Coded,
}

impl MixingSetting {
    /// As the API says it: `auto`, `linear` or `coded`.
    pub fn name(self) -> &'static str {
        match self {
            MixingSetting::Auto => "auto",
            MixingSetting::Linear => "linear",
            MixingSetting::Coded => "coded",
        }
    }

    /// From the API's word.
    pub fn parse(s: &str) -> Result<MixingSetting, String> {
        match s {
            "auto" => Ok(MixingSetting::Auto),
            "linear" => Ok(MixingSetting::Linear),
            "coded" => Ok(MixingSetting::Coded),
            _ => Err(format!("setting: auto, linear or coded, not {s:?}")),
        }
    }
}

/// What the program is mixed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// The samples as they are coded: half of white and black is 126.
    #[default]
    Coded,
    /// Light: half of white and black is half the light, 180.
    Linear,
}

impl Mode {
    /// As the state says it.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Coded => "coded",
            Mode::Linear => "linear",
        }
    }
}

/// The nits of the SDR white in the program's light (BT.2408).
pub const WHITE_NITS: f32 = 203.0;

/// The settings of the mixing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixingPrefs {
    /// Auto, linear or coded.
    pub setting: MixingSetting,
    /// How light above the SDR white is brought under it in linear mixing: an HDR source on an
    /// SDR program, and an HDR program's SDR copy. Taken up by the next frame.
    pub shoulder: Shoulder,
    /// Auto: the part of a frame's time that mixing one may take in the trial (0 to 1). The
    /// rest is for what else the GPU does: inputs' pictures, scenes, encoding. Default 0.6.
    pub share: f32,
    /// Auto: so many frames in a row left out because the GPU was still busy, or as many more
    /// among others, and the switcher goes back to coded mixing until it starts again.
    /// Default 30.
    pub late_run: u32,
    /// The frames the trial measures. Default 12.
    pub trial_frames: u32,
}

impl Default for MixingPrefs {
    fn default() -> MixingPrefs {
        MixingPrefs {
            setting: MixingSetting::Auto,
            shoulder: Shoulder::default(),
            share: 0.6,
            late_run: 30,
            trial_frames: 12,
        }
    }
}

impl MixingPrefs {
    /// These with another shoulder: `knee` (0 to 1, the SDR white's part up to which light
    /// stays as it is) and `peak_nits` (203 to 10000, what becomes white); one not given stays.
    pub fn with_shoulder(
        mut self,
        knee: Option<f32>,
        peak_nits: Option<f32>,
    ) -> Result<MixingPrefs, String> {
        if let Some(k) = knee {
            if !(0.0..=1.0).contains(&k) {
                return Err(format!("knee: 0 to 1, not {k}"));
            }
            self.shoulder.knee = k;
        }
        if let Some(n) = peak_nits {
            if !(WHITE_NITS..=10_000.0).contains(&n) {
                return Err(format!("peak_nits: {WHITE_NITS} to 10000, not {n}"));
            }
            self.shoulder.peak = n / WHITE_NITS;
        }
        Ok(self)
    }

    /// The shoulder's peak in nits.
    pub fn peak_nits(&self) -> f32 {
        (self.shoulder.peak * WHITE_NITS).round()
    }
}

/// What trying linear mixing on this GPU found.
#[derive(Debug, Clone, PartialEq)]
pub enum Trial {
    /// A dissolve of two pictures of the program's size took `ms`, of a frame of `frame_ms`.
    Took { ms: f64, frame_ms: f64 },
    /// Works; how long it takes wasn't measured (the setting is linear).
    Works,
    /// The program is larger than the GPU's largest texture, this many pixels a side.
    TooSmall(u32),
    /// It didn't work, and why.
    Failed(String),
}

impl Trial {
    /// From the times of the trial's frames: their middle one, so that one held up by other
    /// work decides nothing. `None`: none.
    pub fn of(mut took: Vec<Duration>, frame: Duration) -> Option<Trial> {
        took.sort_unstable();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        Some(Trial::Took {
            ms: ms(*took.get(took.len() / 2)?),
            frame_ms: ms(frame),
        })
    }
}

/// Why a mode is in use.
#[derive(Debug, Clone, PartialEq)]
pub enum Why {
    /// The CPU composes.
    OnCpu,
    /// The GPU failed, and the CPU composes.
    GpuFailed,
    /// Set so.
    Set,
    /// Not tried yet.
    NotTried,
    /// The trial took this long of the time allowed (ms).
    KeepsUp(f64, f64),
    TooSlow(f64, f64),
    /// Frames were left out in linear mixing since.
    FellBehind,
    /// The GPU can't: its largest texture's side, or what it said.
    TooSmall(u32),
    Failed(String),
}

impl Why {
    /// As the log and the state say it.
    pub fn text(&self) -> String {
        match self {
            Why::OnCpu => "the CPU composes, which mixes coded samples only".into(),
            Why::GpuFailed => {
                "the GPU failed and the CPU composes, which mixes coded samples only".into()
            }
            Why::Set => "set so".into(),
            Why::NotTried => "linear mixing not tried on this GPU yet".into(),
            Why::KeepsUp(ms, most) => {
                format!("the GPU keeps up: {ms:.1} ms a frame of {most:.1} ms allowed")
            }
            Why::TooSlow(ms, most) => format!(
                "the GPU is too slow for linear mixing: {ms:.1} ms a frame of {most:.1} ms allowed"
            ),
            Why::FellBehind => "the GPU fell behind with linear mixing".into(),
            Why::TooSmall(n) => {
                format!("the program is larger than this GPU's textures ({n} pixels a side)")
            }
            Why::Failed(e) => format!("linear mixing doesn't work on this GPU: {e}"),
        }
    }
}

/// A change of the mode.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub from: Mode,
    pub to: Mode,
    pub why: Why,
}

/// The mode from frame to frame.
#[derive(Debug, Clone, Default)]
pub struct Chooser {
    mode: Mode,
    why: Option<Why>,
    /// What the GPU in use was found to do.
    trial: Option<Trial>,
    /// A mode wanted while something is on the program.
    waiting: Option<Mode>,
    /// Quarters of a frame: four for one left out, one less for one that wasn't.
    late: u32,
    /// Auto: it fell behind, and stays coded.
    slow: bool,
    /// A first choice was made.
    decided: bool,
    switches: u64,
    changed_on_air: u64,
    cpu_frames: u64,
}

impl Chooser {
    /// The mode wanted on the GPU, and why.
    fn wanted(&self, prefs: &MixingPrefs) -> (Mode, Why) {
        let auto = match prefs.setting {
            MixingSetting::Coded => return (Mode::Coded, Why::Set),
            MixingSetting::Linear => false,
            MixingSetting::Auto => true,
        };
        match &self.trial {
            None => (Mode::Coded, Why::NotTried),
            Some(Trial::TooSmall(n)) => (Mode::Coded, Why::TooSmall(*n)),
            Some(Trial::Failed(e)) => (Mode::Coded, Why::Failed(e.clone())),
            Some(_) if !auto => (Mode::Linear, Why::Set),
            Some(_) if self.slow => (Mode::Coded, Why::FellBehind),
            // (Tried while it was set: how long it takes isn't known.)
            Some(Trial::Works) => (Mode::Coded, Why::NotTried),
            Some(Trial::Took { ms, frame_ms }) => {
                let most = frame_ms * f64::from(prefs.share.clamp(0.0, 1.0));
                match *ms <= most {
                    true => (Mode::Linear, Why::KeepsUp(*ms, most)),
                    false => (Mode::Coded, Why::TooSlow(*ms, most)),
                }
            }
        }
    }

    /// Whether the GPU in use is to be tried before `prefs` can be followed.
    pub fn needs_trial(&self, prefs: &MixingPrefs) -> bool {
        match prefs.setting {
            MixingSetting::Coded => false,
            MixingSetting::Linear => self.trial.is_none(),
            MixingSetting::Auto => matches!(self.trial, None | Some(Trial::Works)),
        }
    }

    /// What a trial on the GPU in use found.
    pub fn tried(&mut self, trial: Trial) {
        self.trial = Some(trial);
    }

    /// The first choice, before the first frame: what `trial` found (`None`: not tried, as the
    /// setting needs none).
    pub fn start(&mut self, prefs: &MixingPrefs, trial: Option<Trial>) -> Mode {
        self.trial = trial;
        let (mode, why) = self.wanted(prefs);
        (self.mode, self.why) = (mode, Some(why));
        (self.waiting, self.late, self.slow, self.decided) = (None, 0, false, true);
        mode
    }

    /// The setting was given anew: a GPU that fell behind, or on which linear mixing didn't
    /// work, gets another chance.
    pub fn set_anew(&mut self) {
        (self.late, self.slow) = (0, false);
        self.trial = self.trial.take().filter(|t| !matches!(t, Trial::Failed(_)));
    }

    /// The mode for the next frame. `late`: this one was left out, as the GPU was still busy;
    /// `off_air`: nothing is on the program. A change is told once.
    pub fn next(&mut self, prefs: &MixingPrefs, late: bool, off_air: bool) -> Option<Change> {
        if self.mode == Mode::Linear && prefs.setting == MixingSetting::Auto {
            self.late = match late {
                true => self.late + 4,
                false => self.late.saturating_sub(1),
            };
            if self.late >= prefs.late_run.max(1).saturating_mul(4) {
                (self.late, self.slow) = (0, true);
            }
        }
        // (By far the usual case: nothing to look at.)
        let (mode, why) = self.wanted(prefs);
        if mode == self.mode {
            self.waiting = None;
            if self.why.as_ref() != Some(&why) {
                self.why = Some(why);
            }
            return None;
        }
        // (Before the first choice, nobody has seen another.)
        if !off_air && self.decided {
            self.waiting = Some(mode);
            return None;
        }
        Some(self.change(mode, why))
    }

    fn change(&mut self, to: Mode, why: Why) -> Change {
        let from = std::mem::replace(&mut self.mode, to);
        self.why = Some(why.clone());
        (self.waiting, self.late, self.decided) = (None, 0, true);
        self.switches += 1;
        Change { from, to, why }
    }

    /// The GPU failed: the CPU composes from this frame on, on the coded samples, `off_air` or
    /// not. What the next GPU can do is found out again.
    pub fn lost(&mut self, off_air: bool) -> Option<Change> {
        self.trial = None;
        self.waiting = None;
        if self.mode == Mode::Coded {
            self.why = Some(Why::GpuFailed);
            return None;
        }
        self.changed_on_air += u64::from(!off_air);
        Some(self.change(Mode::Coded, Why::GpuFailed))
    }

    /// One frame was too much for the GPU and was composed on the CPU: in linear mixing, that
    /// frame looks different.
    pub fn on_cpu_once(&mut self) {
        self.cpu_frames += u64::from(self.mode == Mode::Linear);
    }

    /// The mode now.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Why.
    pub fn why(&self) -> String {
        self.why.as_ref().unwrap_or(&Why::OnCpu).text()
    }

    /// The mode that is taken once nothing is on the program.
    pub fn waiting(&self) -> Option<Mode> {
        self.waiting
    }

    /// Whether a first choice was made (never while the CPU composes from the start).
    pub fn decided(&self) -> bool {
        self.decided
    }

    /// What the trial's frame took, and the most it may take with `prefs` (ms), once measured.
    pub fn measured(&self, prefs: &MixingPrefs) -> Option<(f64, f64)> {
        match self.trial {
            Some(Trial::Took { ms, frame_ms }) => {
                Some((ms, frame_ms * f64::from(prefs.share.clamp(0.0, 1.0))))
            }
            _ => None,
        }
    }

    /// Times the mode changed since the start; those with something on the program (the GPU
    /// failed); and frames composed on the CPU while the mode was linear.
    pub fn counts(&self) -> (u64, u64, u64) {
        (self.switches, self.changed_on_air, self.cpu_frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Trial = Trial::Took {
        ms: 4.0,
        frame_ms: 16.0,
    };
    const SLOW: Trial = Trial::Took {
        ms: 12.0,
        frame_ms: 16.0,
    };

    fn set(setting: MixingSetting) -> MixingPrefs {
        MixingPrefs {
            setting,
            ..Default::default()
        }
    }

    #[test]
    fn auto_is_linear_where_the_gpu_keeps_up() {
        let auto = MixingPrefs::default();
        assert_eq!(auto.setting, MixingSetting::Auto);
        let begun = |p: &MixingPrefs, t: Option<Trial>| {
            let mut c = Chooser::default();
            assert!(!c.decided());
            let mode = c.start(p, t);
            assert!(c.decided());
            (mode, c.why())
        };
        assert_eq!(begun(&auto, Some(FAST)).0, Mode::Linear);
        let (mode, why) = begun(&auto, Some(SLOW));
        assert_eq!(mode, Mode::Coded);
        assert!(why.contains("12.0 ms") && why.contains("9.6 ms"), "{why}");
        assert_eq!(begun(&auto, Some(Trial::TooSmall(2048))).0, Mode::Coded);
        let failed = Trial::Failed("no".into());
        assert_eq!(begun(&auto, Some(failed.clone())).0, Mode::Coded);
        // Forced: whatever it takes, but not where it can't be.
        let linear = set(MixingSetting::Linear);
        assert_eq!(begun(&linear, Some(SLOW)).0, Mode::Linear);
        assert_eq!(begun(&linear, Some(Trial::Works)).0, Mode::Linear);
        assert_eq!(begun(&linear, Some(failed)).0, Mode::Coded);
        assert_eq!(begun(&set(MixingSetting::Coded), None).0, Mode::Coded);
        // The share is a setting.
        let more = MixingPrefs { share: 0.8, ..auto };
        assert_eq!(begun(&more, Some(SLOW)).0, Mode::Linear);
    }

    /// Slow frames send auto back to coded, once nothing is on the program, and it stays
    /// there; a few among many don't.
    #[test]
    fn a_gpu_that_falls_behind_goes_to_coded_and_stays() {
        let p = MixingPrefs::default();
        let mut c = Chooser::default();
        c.start(&p, Some(FAST));
        // One frame in five late, for long: it stays.
        for k in 0..1000 {
            assert_eq!(c.next(&p, k % 5 == 0, false), None);
        }
        assert_eq!((c.mode(), c.waiting()), (Mode::Linear, None));
        // All late, on air: wanted, not taken.
        for _ in 0..500 {
            assert_eq!(c.next(&p, true, false), None);
        }
        assert_eq!((c.mode(), c.waiting()), (Mode::Linear, Some(Mode::Coded)));
        let change = c.next(&p, false, true).expect("off air: now");
        assert_eq!((change.from, change.to), (Mode::Linear, Mode::Coded));
        assert_eq!(change.why, Why::FellBehind);
        for k in 0..10_000 {
            assert_eq!(c.next(&p, false, k % 2 == 0), None);
        }
        assert_eq!((c.mode(), c.counts()), (Mode::Coded, (1, 0, 0)));
        // Set anew, it gets another chance.
        c.set_anew();
        assert_eq!(c.next(&p, false, true).map(|c| c.to), Some(Mode::Linear));
        // Forced linear, late frames change nothing.
        let forced = set(MixingSetting::Linear);
        for _ in 0..500 {
            assert_eq!(c.next(&forced, true, true), None);
        }
        assert_eq!(c.mode(), Mode::Linear);
    }

    #[test]
    fn a_new_setting_waits_until_nothing_is_on_the_program() {
        let mut c = Chooser::default();
        c.start(&MixingPrefs::default(), Some(FAST));
        let coded = set(MixingSetting::Coded);
        for _ in 0..100 {
            assert_eq!(c.next(&coded, false, false), None);
        }
        assert_eq!(c.waiting(), Some(Mode::Coded));
        // Taken back meanwhile: nothing waits.
        assert_eq!(c.next(&MixingPrefs::default(), false, false), None);
        assert_eq!(c.waiting(), None);
        assert_eq!(c.next(&coded, false, true).map(|c| c.why), Some(Why::Set));
        assert_eq!((c.mode(), c.waiting()), (Mode::Coded, None));
    }

    /// Started coded, nothing was tried: linear or auto then need a trial first.
    #[test]
    fn a_trial_is_asked_for_when_the_setting_needs_one() {
        let (coded, linear) = (set(MixingSetting::Coded), set(MixingSetting::Linear));
        let auto = MixingPrefs::default();
        let mut c = Chooser::default();
        c.start(&coded, None);
        assert!(!c.needs_trial(&coded));
        assert!(c.needs_trial(&linear) && c.needs_trial(&auto));
        assert_eq!(c.next(&linear, false, true), None);
        c.tried(Trial::Works);
        assert!(!c.needs_trial(&linear) && c.needs_trial(&auto));
        assert_eq!(
            c.next(&linear, false, true).map(|c| c.to),
            Some(Mode::Linear)
        );
        c.tried(FAST);
        assert!(!c.needs_trial(&auto));
        assert_eq!(c.next(&auto, false, true), None);
        assert_eq!(c.mode(), Mode::Linear);
        // One that failed is tried again when the setting is given again.
        c.start(&auto, Some(Trial::Failed("no".into())));
        assert!(!c.needs_trial(&auto));
        c.set_anew();
        assert!(c.needs_trial(&auto));
    }

    /// The GPU lost on air: coded at once, and counted; the next GPU is tried, and linear comes
    /// back only once nothing is on the program.
    #[test]
    fn a_lost_gpu_changes_the_mode_on_air_and_says_so() {
        let p = MixingPrefs::default();
        let mut c = Chooser::default();
        c.start(&p, Some(FAST));
        c.on_cpu_once();
        let change = c.lost(false).expect("the CPU mixes otherwise");
        assert_eq!((change.to, change.why), (Mode::Coded, Why::GpuFailed));
        assert_eq!(c.counts(), (1, 1, 1));
        c.on_cpu_once();
        assert_eq!(c.counts(), (1, 1, 1), "coded: that frame looks the same");
        assert!(c.needs_trial(&p));
        c.tried(FAST);
        assert_eq!(c.next(&p, false, false), None);
        assert_eq!(c.waiting(), Some(Mode::Linear));
        assert_eq!(c.next(&p, false, true).map(|c| c.to), Some(Mode::Linear));
        assert_eq!(c.counts(), (2, 1, 1));
        // Lost while coded: nothing changes.
        c.start(&set(MixingSetting::Coded), None);
        assert_eq!(c.lost(false), None);
    }

    #[test]
    fn the_trial_is_its_middle_frame() {
        let ms = Duration::from_millis;
        assert_eq!(Trial::of(Vec::new(), ms(16)), None);
        // One held up for long decides nothing.
        let took = [90, 4, 5, 3, 4].map(ms).to_vec();
        assert_eq!(Trial::of(took, ms(16)), Some(FAST));
    }

    #[test]
    fn the_settings_words_and_limits() {
        use MixingSetting as S;
        for s in [S::Auto, S::Linear, S::Coded] {
            assert_eq!(S::parse(s.name()), Ok(s));
        }
        assert!(S::parse("light").is_err());
        let p = MixingPrefs::default();
        assert_eq!((p.shoulder.knee, p.peak_nits()), (1.0, 1000.0));
        let soft = p.with_shoulder(Some(0.75), Some(4000.0)).unwrap();
        assert_eq!((soft.shoulder.knee, soft.peak_nits()), (0.75, 4000.0));
        assert_eq!(soft.with_shoulder(None, None), Ok(soft));
        assert!(p.with_shoulder(Some(1.5), None).is_err());
        assert!(p.with_shoulder(None, Some(100.0)).is_err());
        assert!(p.with_shoulder(Some(f32::NAN), None).is_err());
    }
}
