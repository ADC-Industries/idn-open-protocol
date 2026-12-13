//! The setup checker's GPU and FFmpeg checks ([`idn_doctor`]): which
//! hardware encoders work here and where pictures are decoded.
//!
//! ```no_run
//! use idn_doctor::{self as doctor, Options};
//!
//! let mut report = doctor::run(&Options::default());
//! idn_ffmpeg::doctor::add(&mut report, &idn_ffmpeg::Ffmpeg::probe());
//! ```

use crate::Ffmpeg;
use idn_doctor::{Check, GpuFact, Group, Report, Status, ids};

/// Adds the GPU checks ([`Group::Gpu`]) and facts to `report`, from what `ff` found
/// ([`Ffmpeg::probe`]; probing takes a fraction of a second).
pub fn add(report: &mut Report, ff: &Ffmpeg) {
    for c in checks(ff, &mut report.facts.gpu) {
        report.checks.push(c);
    }
}

/// The GPU checks alone (for a program that shows progress: each as it comes); `fact`
/// gets what was found.
pub fn checks(ff: &Ffmpeg, fact: &mut Option<GpuFact>) -> Vec<Check> {
    let pairs = |l: &[(idn_open_protocol::codec::Codec, crate::Backend)]| -> Vec<(String, String)> {
        l.iter()
            .map(|(c, b)| (c.name().to_owned(), b.label().to_owned()))
            .collect()
    };
    let f = GpuFact {
        name: gpu_name(),
        encoders: pairs(ff.encoders()),
        cpu_encoders: pairs(&ff.cpu_encoders),
        decoders: ff.decoders.iter().map(|c| c.name().to_owned()).collect(),
        hw_decoder: ff.hw_decode.as_ref().map(|h| h.name.to_owned()),
    };
    let on = f
        .name
        .as_deref()
        .map_or(String::new(), |n| format!(" on {n}"));
    let list = |l: &[(String, String)]| {
        l.iter()
            .map(|(c, b)| format!("{c} ({b})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let enc = if f.encoders.is_empty() {
        Check::new(
            Group::Gpu,
            ids::GPU_ENCODERS,
            "GPU encoding",
            Status::Ok,
            "no GPU encoder works here: outputs send SpeedHQ, encoded on the CPU (fine for 1080p)",
        )
        .fix("For H.264/HEVC/AV1 outputs, install the GPU's video driver (Mesa VA-API for AMD and Intel on Linux, NVIDIA's driver for NVENC).")
    } else {
        Check::new(
            Group::Gpu,
            ids::GPU_ENCODERS,
            "GPU encoding",
            Status::Ok,
            format!("GPU encoders{on}: {}", list(&f.encoders)),
        )
    };
    let dec = Check::new(
        Group::Gpu,
        ids::GPU_DECODERS,
        "GPU decoding",
        Status::Ok,
        decoding_words(f.hw_decoder.as_deref(), ff.decoding()),
    );
    *fact = Some(f);
    vec![enc, dec]
}

/// Where compressed video is decoded, as the decoders open (`Ffmpeg::open_ff`): with the
/// GPU's decoder `hw` and the machine's `choice` (bug run 2026-12: said software first,
/// the GPU only when software fell behind, the opposite of what they do).
fn decoding_words(hw: Option<&str>, choice: crate::DecoderChoice) -> String {
    use crate::DecoderChoice;
    match (hw, choice) {
        (None, _) => {
            "compressed video is decoded in software on every core (no GPU decoder opened)"
                .to_owned()
        }
        (Some(d), DecoderChoice::Software) => format!(
            "compressed video is decoded in software on every core: this machine is set to software decoding (the GPU's, {d}, is not used)"
        ),
        (Some(d), DecoderChoice::Gpu) => format!(
            "compressed video is decoded on the GPU ({d}) where it decodes the codec, else in software"
        ),
        (Some(d), DecoderChoice::Auto) => format!(
            "compressed video is decoded on the GPU ({d}) where it decodes the codec, measured against software on every core: software is kept only when the GPU falls behind or costs clearly more CPU"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::decoding_words;
    use crate::DecoderChoice;

    #[test]
    fn gpu_decoding_is_said_as_the_decoders_open() {
        let auto = decoding_words(Some("vaapi"), DecoderChoice::Auto);
        assert!(auto.contains("decoded on the GPU (vaapi)"), "{auto}");
        assert!(!auto.contains("1080p"), "{auto}");
        let gpu = decoding_words(Some("cuda"), DecoderChoice::Gpu);
        assert!(gpu.contains("decoded on the GPU (cuda)"), "{gpu}");
        let sw = decoding_words(Some("vaapi"), DecoderChoice::Software);
        assert!(sw.contains("set to software decoding"), "{sw}");
        assert!(decoding_words(None, DecoderChoice::Auto).contains("no GPU decoder opened"));
    }
}

#[cfg(target_os = "linux")]
fn gpu_name() -> Option<String> {
    crate::choose::gpu_name()
}

#[cfg(not(target_os = "linux"))]
fn gpu_name() -> Option<String> {
    None
}
