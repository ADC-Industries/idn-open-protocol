//! The compositor's chroma (spec/extensions/idn-switcher.md §S.2a): 4:2:2, or 4:2:0 while
//! every live video input is 4:2:0 (NDI|HX, H.264 and HEVC cameras, decoded files), chosen
//! by the switcher itself from what is on air or in use, with a hold before it goes back
//! to 4:2:0 so one input coming and going doesn't make it switch every frame.
//!
//! This module is the choice alone (no engine state): what is live goes in as
//! [`Live`] and [`Forced`] items, the setting as [`ChromaSetting`], and [`Chooser`] keeps
//! the mode from frame to frame.

pub use crate::frame::Sampling;

/// The per-switcher setting (the `compositor_chroma` command's `setting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChromaSetting {
    /// 4:2:0 while every live video input is 4:2:0 and nothing forces 4:2:2 (the default).
    #[default]
    Auto,
    /// 4:2:2 always.
    Always422,
    /// 4:2:0 always, but for what forces 4:2:2 (a chroma or colour key in use, graphics
    /// with "4:2:2 for graphics" on): those still win.
    Always420,
}

impl ChromaSetting {
    /// As the API says it: `auto`, `422` or `420`.
    pub fn name(self) -> &'static str {
        match self {
            ChromaSetting::Auto => "auto",
            ChromaSetting::Always422 => "422",
            ChromaSetting::Always420 => "420",
        }
    }

    /// From the API's word (`auto`, `422`, `420`; `4:2:2` and `4:2:0` too).
    pub fn parse(s: &str) -> Result<ChromaSetting, String> {
        match s {
            "auto" => Ok(ChromaSetting::Auto),
            "422" | "4:2:2" => Ok(ChromaSetting::Always422),
            "420" | "4:2:0" => Ok(ChromaSetting::Always420),
            _ => Err(format!("setting: auto, 422 or 420, not {s:?}")),
        }
    }
}

/// The settings of the compositor's chroma, as kept in the switcher's state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromaPrefs {
    /// Auto, 4:2:2 always or 4:2:0 always.
    pub setting: ChromaSetting,
    /// "4:2:2 for graphics": a title, still, slideshow or fed picture on air forces 4:2:2
    /// (coloured text edges stay sharp). Off by default: graphics don't decide the mode.
    pub graphics_422: bool,
    /// Seconds the conditions for 4:2:0 must hold before the compositor goes back to it
    /// (0–60; 4:2:2 is taken at once).
    pub hold_s: f32,
}

/// The hold before going back to 4:2:0 when nothing says otherwise.
pub const DEFAULT_HOLD_S: f32 = 2.0;

impl Default for ChromaPrefs {
    fn default() -> ChromaPrefs {
        ChromaPrefs {
            setting: ChromaSetting::Auto,
            graphics_422: false,
            hold_s: DEFAULT_HOLD_S,
        }
    }
}

/// An input's own pictures, as they arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Native {
    /// No picture yet: it decides nothing.
    Unknown,
    S420,
    S422,
    S444,
}

impl Native {
    /// Its number as an input keeps it (0 unknown, 1 4:2:0, 2 4:2:2, 3 4:4:4).
    pub fn code(self) -> u8 {
        match self {
            Native::Unknown => 0,
            Native::S420 => 1,
            Native::S422 => 2,
            Native::S444 => 3,
        }
    }

    /// From [`code`](Self::code).
    pub fn from_code(c: u8) -> Native {
        match c {
            1 => Native::S420,
            2 => Native::S422,
            3 => Native::S444,
            _ => Native::Unknown,
        }
    }

    /// From a picture's layout.
    pub fn of_fourcc(f: idn_open_protocol::shq::Fourcc) -> Native {
        use idn_open_protocol::shq::Fourcc;
        match f {
            Fourcc::Shq0 => Native::S420,
            Fourcc::Shq2 | Fourcc::Shq7 => Native::S422,
            Fourcc::Shq4 | Fourcc::Shq9 => Native::S444,
        }
    }

    /// As the state says it (`""` unknown).
    pub fn name(self) -> &'static str {
        match self {
            Native::Unknown => "",
            Native::S420 => "4:2:0",
            Native::S422 => "4:2:2",
            Native::S444 => "4:4:4",
        }
    }
}

/// One live input, as the choice sees it, by its id (its label is looked up only when the
/// reason is said, [`Why::text`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    /// A video input (a camera, a file, a stream): its id and its pictures' chroma.
    Video(u32, Native),
    /// A graphic on air (a title, a still, a slideshow, a picture fed by the host): its
    /// id. RGBA at heart; 4:2:0 is fine for it unless "4:2:2 for graphics" is on.
    Graphic(u32),
}

/// What forces 4:2:2 whatever the inputs and the setting. (An HDR program no longer
/// does: it is composed and sent in 4:2:0 too, §S.2a.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forced {
    /// A chroma key on a live input (its id): the key is cut from the chroma, so its
    /// edge has the chroma's rows.
    ChromaKey(u32),
    /// A colour key on a live input (its id): keyed on luma and chroma together, its
    /// edge likewise.
    ColourKey(u32),
}

/// Why a mode is wanted, with the inputs by id: no text is made each frame, only when it
/// is said ([`Why::text`]: on a change, or when the state is asked for).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// No choice made yet (4:2:2).
    NotChosen,
    /// What forces 4:2:2; `true` when it wins over "4:2:0 always".
    Forced(Forced, bool),
    /// A graphic on air with "4:2:2 for graphics" on.
    Graphic(u32),
    /// Set to 4:2:2 always.
    Set422,
    /// Set to 4:2:0 always.
    Set420,
    /// A live video input whose pictures are 4:2:2 or 4:4:4.
    Fuller(u32, Native),
    /// Every live video input is 4:2:0.
    All420,
    /// No 4:2:2 video input live (none with a picture yet, or graphics only).
    No422,
}

impl Why {
    /// The mode this reason is for.
    pub fn sampling(self) -> Sampling {
        match self {
            Why::Set420 | Why::All420 | Why::No422 => Sampling::S420,
            Why::NotChosen
            | Why::Forced(..)
            | Why::Graphic(_)
            | Why::Set422
            | Why::Fuller(..) => Sampling::S422,
        }
    }

    /// As the log and the state say it ("4:2:2: input CAM 2 is 4:2:2"), with `label`
    /// giving an input's label from its id.
    pub fn text(self, label: &dyn Fn(u32) -> String) -> String {
        let why = match self {
            Why::NotChosen => "not chosen yet".to_owned(),
            Why::Forced(f, over) => {
                let over = if over { " (over \"4:2:0 always\")" } else { "" };
                match f {
                    Forced::ChromaKey(id) => format!("chroma key on {}{over}", label(id)),
                    Forced::ColourKey(id) => format!("colour key on {}{over}", label(id)),
                }
            }
            Why::Graphic(id) => format!("graphic {} on air (4:2:2 for graphics)", label(id)),
            Why::Set422 => "set to 4:2:2".to_owned(),
            Why::Set420 => "set to 4:2:0".to_owned(),
            Why::Fuller(id, n) => format!("input {} is {}", label(id), n.name()),
            Why::All420 => "every live video input is 4:2:0".to_owned(),
            Why::No422 => "no 4:2:2 video input live".to_owned(),
        };
        format!("{}: {why}", self.sampling().name())
    }
}

/// The mode a frame wants and why (`Why::Fuller(2, Native::S422)`, said as "4:2:2: input
/// CAM 2 is 4:2:2"). Plain values: made each frame without allocating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    pub sampling: Sampling,
    pub why: Why,
}

/// The mode the inputs, what is forced and the settings want now (before the hold).
pub fn want(prefs: &ChromaPrefs, live: &[Live], forced: &[Forced]) -> Wanted {
    let w = |why: Why| Wanted {
        sampling: why.sampling(),
        why,
    };
    // What forces 4:2:2 wins over everything, "4:2:0 always" too.
    if let Some(&f) = forced.first() {
        return w(Why::Forced(f, prefs.setting == ChromaSetting::Always420));
    }
    if prefs.graphics_422
        && let Some(&Live::Graphic(id)) = live.iter().find(|l| matches!(l, Live::Graphic(_)))
    {
        return w(Why::Graphic(id));
    }
    match prefs.setting {
        ChromaSetting::Always422 => return w(Why::Set422),
        ChromaSetting::Always420 => return w(Why::Set420),
        ChromaSetting::Auto => {}
    }
    let fuller = live.iter().find_map(|l| match *l {
        Live::Video(id, n @ (Native::S422 | Native::S444)) => Some((id, n)),
        _ => None,
    });
    if let Some((id, n)) = fuller {
        return w(Why::Fuller(id, n));
    }
    let any_420 = live
        .iter()
        .any(|l| matches!(l, Live::Video(_, Native::S420)));
    w(if any_420 { Why::All420 } else { Why::No422 })
}

/// The mode from frame to frame: 4:2:2 is taken at once (a 4:2:2 picture never loses its
/// chroma's rows, and a key is never cut at half the rows); 4:2:0 only once it has been
/// wanted for `hold` frames in a row, so an input that comes and goes keeps the program in
/// 4:2:2 rather than switching it every frame. The first choice is taken at once. A switch
/// takes effect on the frame it is chosen for: each frame is wholly one or the other.
#[derive(Debug, Clone)]
pub struct Chooser {
    mode: Sampling,
    why: Why,
    /// Frames in a row 4:2:0 has been wanted while in 4:2:2.
    waited: u32,
    /// No choice made yet.
    fresh: bool,
    /// Times the mode changed.
    switches: u64,
}

impl Default for Chooser {
    fn default() -> Chooser {
        Chooser {
            mode: Sampling::S422,
            why: Why::NotChosen,
            waited: 0,
            fresh: true,
            switches: 0,
        }
    }
}

impl Chooser {
    /// The mode for the next frame, given what it wants and the hold in frames.
    pub fn next(&mut self, w: Wanted, hold: u32) -> Sampling {
        if self.fresh {
            self.fresh = false;
            self.mode = w.sampling;
            self.why = w.why;
            return self.mode;
        }
        if w.sampling == self.mode {
            self.waited = 0;
            self.why = w.why;
            return self.mode;
        }
        match w.sampling {
            Sampling::S422 => {
                self.waited = 0;
                self.mode = Sampling::S422;
                self.why = w.why;
                self.switches += 1;
            }
            Sampling::S420 => {
                self.waited += 1;
                if self.waited >= hold {
                    self.waited = 0;
                    self.mode = Sampling::S420;
                    self.why = w.why;
                    self.switches += 1;
                }
            }
        }
        self.mode
    }

    /// The mode now.
    pub fn mode(&self) -> Sampling {
        self.mode
    }

    /// Why ("4:2:2: chroma key on CAM 1"; while 4:2:0 is waited for, said so), with
    /// `label` giving an input's label from its id.
    pub fn why(&self, label: &dyn Fn(u32) -> String) -> String {
        let text = self.why.text(label);
        if self.waited > 0 {
            format!("{text} (holding before 4:2:0)")
        } else {
            text
        }
    }

    /// Times the mode changed since the start.
    pub fn switches(&self) -> u64 {
        self.switches
    }
}

/// The hold in frames for `prefs` at `fps` (numerator, denominator).
pub fn hold_frames(prefs: &ChromaPrefs, fps: (u32, u32)) -> u32 {
    let rate = fps.0.max(1) as f32 / fps.1.max(1) as f32;
    (prefs.hold_s.clamp(0.0, 60.0) * rate).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAM1: u32 = 1;
    const CAM2: u32 = 2;
    const CAM3: u32 = 3;
    const SCREEN: u32 = 4;
    const LOWER_THIRD: u32 = 5;
    const NAME: u32 = 6;
    const LOGO: u32 = 7;

    /// The inputs' labels, as the engine looks them up when a reason is said.
    fn label(id: u32) -> String {
        let name = match id {
            CAM1 => "CAM 1",
            CAM2 => "CAM 2",
            CAM3 => "CAM 3",
            SCREEN => "Screen",
            LOWER_THIRD => "Lower third",
            NAME => "Name",
            LOGO => "Logo",
            _ => "?",
        };
        name.to_owned()
    }

    fn cam(id: u32, n: Native) -> Live {
        Live::Video(id, n)
    }

    /// What a choice says, with the labels above.
    fn said(w: Wanted) -> String {
        w.why.text(&label)
    }

    /// Every live video input 4:2:0: 4:2:0; one 4:2:2 or 4:4:4 among them: 4:2:2, saying
    /// which; inputs with no picture yet and graphics decide nothing.
    #[test]
    fn the_inputs_decide() {
        let p = ChromaPrefs::default();
        let hx = [cam(CAM1, Native::S420), cam(CAM3, Native::S420)];
        assert_eq!(want(&p, &hx, &[]).sampling, Sampling::S420);
        assert_eq!(
            said(want(&p, &hx, &[])),
            "4:2:0: every live video input is 4:2:0"
        );
        let mixed = [
            cam(CAM1, Native::S420),
            cam(CAM2, Native::S422),
            cam(CAM3, Native::S420),
        ];
        let w = want(&p, &mixed, &[]);
        assert_eq!(w.sampling, Sampling::S422);
        assert_eq!(w.why, Why::Fuller(CAM2, Native::S422));
        assert_eq!(said(w), "4:2:2: input CAM 2 is 4:2:2");
        let w = want(&p, &[cam(SCREEN, Native::S444)], &[]);
        assert_eq!(
            (w.sampling, said(w).as_str()),
            (Sampling::S422, "4:2:2: input Screen is 4:4:4")
        );
        // Nothing yet, and a title on air: 4:2:0 (graphics are 4:2:0-ok by default).
        let quiet = [cam(CAM1, Native::Unknown), Live::Graphic(LOWER_THIRD)];
        assert_eq!(want(&p, &quiet, &[]).sampling, Sampling::S420);
        assert_eq!(said(want(&p, &quiet, &[])), "4:2:0: no 4:2:2 video input live");
        assert_eq!(want(&p, &[], &[]).sampling, Sampling::S420);
    }

    /// "4:2:2 for graphics": a graphic on air forces 4:2:2; off, it doesn't.
    #[test]
    fn graphics_force_422_when_asked() {
        let live = [cam(CAM1, Native::S420), Live::Graphic(NAME)];
        let mut p = ChromaPrefs::default();
        assert_eq!(want(&p, &live, &[]).sampling, Sampling::S420);
        p.graphics_422 = true;
        let w = want(&p, &live, &[]);
        assert_eq!(w.sampling, Sampling::S422);
        assert_eq!(said(w), "4:2:2: graphic Name on air (4:2:2 for graphics)");
        // With "4:2:0 always" too: the graphics setting still wins.
        p.setting = ChromaSetting::Always420;
        assert_eq!(want(&p, &live, &[]).sampling, Sampling::S422);
    }

    /// A chroma key or a colour key force 4:2:2, over "4:2:0 always" too;
    /// "4:2:2 always" is 4:2:2 whatever the inputs.
    #[test]
    fn forced_cases_and_the_override() {
        let hx = [cam(CAM1, Native::S420)];
        let mut p = ChromaPrefs::default();
        let key = [Forced::ChromaKey(CAM1)];
        let w = want(&p, &hx, &key);
        assert_eq!(
            (w.sampling, said(w).as_str()),
            (Sampling::S422, "4:2:2: chroma key on CAM 1")
        );
        let w = want(&p, &hx, &[Forced::ColourKey(LOGO)]);
        assert_eq!(
            (w.sampling, said(w).as_str()),
            (Sampling::S422, "4:2:2: colour key on Logo")
        );
        p.setting = ChromaSetting::Always420;
        let w = want(&p, &[cam(CAM2, Native::S422)], &[]);
        assert_eq!(
            (w.sampling, said(w).as_str()),
            (Sampling::S420, "4:2:0: set to 4:2:0")
        );
        let w = want(&p, &hx, &key);
        assert_eq!(w.sampling, Sampling::S422);
        assert_eq!(said(w), "4:2:2: chroma key on CAM 1 (over \"4:2:0 always\")");
        p.setting = ChromaSetting::Always422;
        let w = want(&p, &hx, &[]);
        assert_eq!(
            (w.sampling, said(w).as_str()),
            (Sampling::S422, "4:2:2: set to 4:2:2")
        );
        assert_eq!(ChromaSetting::parse("4:2:0"), Ok(ChromaSetting::Always420));
        assert!(ChromaSetting::parse("444").is_err());
        for s in [
            ChromaSetting::Auto,
            ChromaSetting::Always422,
            ChromaSetting::Always420,
        ] {
            assert_eq!(ChromaSetting::parse(s.name()), Ok(s));
        }
    }

    /// 4:2:2 at once; back to 4:2:0 only after the hold; an input flapping every frame
    /// keeps it in 4:2:2 (one switch, not one a frame).
    #[test]
    fn the_hold_stops_flapping() {
        let p = ChromaPrefs::default();
        let hold = hold_frames(&p, (30, 1));
        assert_eq!(hold, 60);
        let hx = [cam(CAM1, Native::S420)];
        let mixed = [cam(CAM1, Native::S420), cam(CAM2, Native::S422)];
        let mut c = Chooser::default();
        assert_eq!(c.why(&label), "4:2:2: not chosen yet");
        // The first choice at once.
        assert_eq!(c.next(want(&p, &hx, &[]), hold), Sampling::S420);
        assert_eq!(c.switches(), 0);
        // A 4:2:2 input appears: 4:2:2 on that very frame.
        assert_eq!(c.next(want(&p, &mixed, &[]), hold), Sampling::S422);
        assert_eq!(c.switches(), 1);
        assert_eq!(c.why(&label), "4:2:2: input CAM 2 is 4:2:2");
        // It comes and goes every frame: 4:2:2 throughout.
        for k in 0..200 {
            let live: &[Live] = if k % 2 == 0 { &hx } else { &mixed };
            assert_eq!(
                c.next(want(&p, live, &[]), hold),
                Sampling::S422,
                "frame {k}"
            );
        }
        assert_eq!(c.switches(), 1);
        // Gone for good: 4:2:0 after the hold, not before.
        for k in 1..hold {
            assert_eq!(
                c.next(want(&p, &hx, &[]), hold),
                Sampling::S422,
                "frame {k}"
            );
            let why = c.why(&label);
            assert!(why.contains("holding"), "{why}");
        }
        assert_eq!(c.next(want(&p, &hx, &[]), hold), Sampling::S420);
        assert_eq!(c.switches(), 2);
        assert_eq!(c.why(&label), "4:2:0: every live video input is 4:2:0");
        // A hold of 0: back at once.
        let quick = ChromaPrefs {
            hold_s: 0.0,
            ..Default::default()
        };
        let mut c = Chooser::default();
        c.next(want(&quick, &mixed, &[]), 0);
        assert_eq!(c.next(want(&quick, &hx, &[]), 0), Sampling::S420);
    }

    /// The reason keeps the input's id, not its label: it is said with the label the
    /// input has when it is asked for (no text made each frame).
    #[test]
    fn the_reason_is_said_with_the_label_of_now() {
        let p = ChromaPrefs::default();
        let mut c = Chooser::default();
        c.next(want(&p, &[cam(CAM2, Native::S422)], &[]), 60);
        assert_eq!(c.why(&label), "4:2:2: input CAM 2 is 4:2:2");
        let renamed = |id: u32| {
            if id == CAM2 {
                "Pulpit".to_owned()
            } else {
                label(id)
            }
        };
        assert_eq!(c.why(&renamed), "4:2:2: input Pulpit is 4:2:2");
        // Every reason's mode is the one it is for.
        for why in [
            Why::NotChosen,
            Why::Forced(Forced::ChromaKey(CAM1), false),
            Why::Graphic(NAME),
            Why::Set422,
            Why::Fuller(SCREEN, Native::S444),
        ] {
            assert_eq!(why.sampling(), Sampling::S422, "{why:?}");
            assert!(why.text(&label).starts_with("4:2:2: "), "{why:?}");
        }
        for why in [Why::Set420, Why::All420, Why::No422] {
            assert_eq!(why.sampling(), Sampling::S420, "{why:?}");
            assert!(why.text(&label).starts_with("4:2:0: "), "{why:?}");
        }
    }

    #[test]
    fn natives_from_layouts() {
        use idn_open_protocol::shq::Fourcc;
        assert_eq!(Native::of_fourcc(Fourcc::Shq0), Native::S420);
        assert_eq!(Native::of_fourcc(Fourcc::Shq7), Native::S422);
        assert_eq!(Native::of_fourcc(Fourcc::Shq9), Native::S444);
        for n in [Native::Unknown, Native::S420, Native::S422, Native::S444] {
            assert_eq!(Native::from_code(n.code()), n);
        }
    }
}
