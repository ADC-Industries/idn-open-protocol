//! Pictures above 8 bits: asked for in 16 bits a sample, made into 10-bit RGB on the
//! display's GPU from all of them (HDR tone-mapped there), and dithered where they are drawn
//! (`crate::render`). An 8-bit picture goes the way it always did.

use super::*;
use idn_open_protocol::color::linear::Shoulder;
use idn_open_protocol::gpu::{GpuHandIn, GpuPicture};
use idn_open_protocol::input::VideoIn;
use idn_open_protocol::picture::Depth;
use idn_open_protocol::shq::Plane16;

/// Whether the input is asked for 16 bits a sample from sources above 8 bits or in HDR: with
/// a real GPU, which makes what is drawn from them (`IDN_DISPLAY_DEEP=0`: never). Without
/// one the CPU's tone map takes 8 bits, and asking would only cost.
pub(super) fn asked(cfg: &Config) -> bool {
    cfg.gpu.is_some()
        && !cfg.gpu_software
        && idn_common::switches::on("IDN_DISPLAY_DEEP")
        && idn_common::switches::on("IDN_DISPLAY_GPU_TONEMAP")
}

/// The 16-bit planes of a picture decoded on the CPU, where they say more than its 8-bit ones.
pub(super) fn planes(v: &VideoIn) -> Option<&[Plane16]> {
    let p = v.picture.precise.as_deref()?;
    (says_more(v.rgb.transfer, v.color.bits) && p.len() >= 3).then_some(p)
}

/// A source in `transfer` and of `bits` has more to show than 8 bits hold. (An 8-bit SDR one
/// decoded with fraction bits hasn't: it stays as it is without them.)
fn says_more(transfer: Transfer, bits: u8) -> bool {
    transfer != Transfer::Sdr || bits > 8
}

/// How light above the SDR white is brought under it: cut off there, or bent under it from
/// `IDN_DISPLAY_TONE_KNEE` on, `IDN_DISPLAY_TONE_PEAK` nits becoming white.
pub(super) fn shoulder() -> Shoulder {
    use idn_common::switches::value;
    let (knee, peak) = (
        value("IDN_DISPLAY_TONE_KNEE"),
        value("IDN_DISPLAY_TONE_PEAK"),
    );
    shoulder_of(knee.as_deref(), peak.as_deref())
}

/// The shoulder two settings ask for; one that isn't a number is as if it weren't set.
fn shoulder_of(knee: Option<&str>, peak: Option<&str>) -> Shoulder {
    let number = |v: Option<&str>| {
        v.and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
    };
    let usual = Shoulder::default();
    let white = ColorConfig::default().sdr_white_nits;
    Shoulder {
        knee: number(knee).map_or(usual.knee, |k| k.clamp(0.0, 1.0)),
        peak: number(peak).map_or(usual.peak, |nits| nits.clamp(white, 10_000.0) / white),
    }
}

/// What the GPU's tone map is used for just now, for its lines in the log.
pub(super) struct About {
    pub(super) what: &'static str,
    /// Both uses said.
    both: bool,
}

const HDR: &str = "HDR tone-mapped";
const SDR: &str = "SDR above 8 bits converted";

impl Default for About {
    fn default() -> Self {
        About {
            what: HDR,
            both: false,
        }
    }
}

impl ToneOnGpu {
    /// `picture` (as `rgb` describes it) made ready to draw on the GPU: one of 16 bits a
    /// sample as 10-bit RGB, an 8-bit HDR one tone-mapped as RGBA. `None`: the CPU's.
    pub(super) fn screen(
        &mut self,
        hand: &GpuHandIn,
        picture: &GpuPicture,
        (w, h): (u32, u32),
        rgb: &ColorConfig,
    ) -> Option<Kind> {
        self.used_for(rgb.transfer);
        if picture.desc.depth == Depth::Sixteen {
            return self
                .with(hand, |t| t.rgb10(hand, picture, w, h, rgb))
                .map(Kind::GpuRgb10);
        }
        self.map(hand, picture, (w, h), rgb).map(Kind::GpuRgba)
    }

    /// The same for `v`, decoded on the CPU: its planes uploaded, the 16-bit ones if it has
    /// them.
    pub(super) fn screen_from_memory(
        &mut self,
        hand: &GpuHandIn,
        v: &VideoIn,
        (w, h): (u32, u32),
    ) -> Option<Kind> {
        self.used_for(v.rgb.transfer);
        if let Some(planes) = planes(v) {
            return self
                .with(hand, |t| t.rgb10_planes(hand, planes, w, h, &v.rgb))
                .map(Kind::GpuRgb10);
        }
        self.map_planes(hand, &v.picture.planes, (w, h), &v.rgb)
            .map(Kind::GpuRgba)
    }

    /// The next picture is in `transfer`. The other use of a tone map there already is said
    /// once too (its first is said as it is made).
    fn used_for(&mut self, transfer: Transfer) {
        let what = if transfer == Transfer::Sdr { SDR } else { HDR };
        if self.about.what == what {
            return;
        }
        self.about.what = what;
        if self.map.is_some() && !self.about.both {
            self.about.both = true;
            idn_common::err_line!("idn-display: {what} on the GPU");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only what 16 bits say more about goes the new way: an 8-bit SDR picture never.
    #[test]
    fn an_8_bit_sdr_picture_keeps_its_way() {
        assert!(!says_more(Transfer::Sdr, 8));
        assert!(says_more(Transfer::Sdr, 10));
        assert!(says_more(Transfer::Sdr, 16));
        assert!(says_more(Transfer::Pq, 8));
        assert!(says_more(Transfer::Hlg, 10));
    }

    #[test]
    fn the_shoulder_is_what_the_settings_say() {
        let usual = Shoulder::default();
        assert_eq!(shoulder_of(None, None), usual);
        assert_eq!(shoulder_of(Some("soft"), Some("NaN")), usual);
        let s = shoulder_of(Some("0.75"), Some(" 2030 "));
        assert_eq!(s.knee, 0.75);
        assert!((s.peak - 10.0).abs() < 1e-5, "{s:?}");
        // Out of range: the nearest that makes sense.
        assert_eq!(shoulder_of(Some("7"), None).knee, 1.0);
        assert_eq!(shoulder_of(Some("-1"), None).knee, 0.0);
        assert_eq!(shoulder_of(None, Some("80")).peak, 1.0);
    }

    /// The log's line for HDR when SDR came first, once.
    #[test]
    fn what_it_is_used_for_follows_the_picture() {
        let mut t = ToneOnGpu::new(true, Default::default());
        assert_eq!(t.about.what, HDR);
        t.used_for(Transfer::Sdr);
        assert_eq!(t.about.what, SDR);
        t.used_for(Transfer::Hlg);
        assert_eq!(t.about.what, HDR);
        assert!(!t.about.both, "nothing there to speak of yet");
    }
}
