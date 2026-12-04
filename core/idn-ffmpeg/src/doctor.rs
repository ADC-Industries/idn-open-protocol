//! The setup checker's GPU and FFmpeg checks ([`idn_open_protocol::doctor`]): which
//! hardware encoders work here and where pictures are decoded.
//!
//! ```no_run
//! use idn_open_protocol::doctor::{self, Options};
//!
//! let mut report = doctor::run(&Options::default());
//! idn_ffmpeg::doctor::add(&mut report, &idn_ffmpeg::Ffmpeg::probe());
//! ```

use crate::Ffmpeg;
use idn_open_protocol::doctor::{Check, GpuFact, Group, Report, Status, ids};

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
    let dec = match &f.hw_decoder {
        Some(d) => Check::new(
            Group::Gpu,
            ids::GPU_DECODERS,
            "GPU decoding",
            Status::Ok,
            format!(
                "compressed video is decoded in software on every core, and on the GPU ({d}) when software falls behind or the picture is larger than 1080p"
            ),
        ),
        None => Check::new(
            Group::Gpu,
            ids::GPU_DECODERS,
            "GPU decoding",
            Status::Ok,
            "compressed video is decoded in software on every core (no GPU decoder opened)",
        ),
    };
    *fact = Some(f);
    vec![enc, dec]
}

#[cfg(target_os = "linux")]
fn gpu_name() -> Option<String> {
    crate::choose::gpu_name()
}

#[cfg(not(target_os = "linux"))]
fn gpu_name() -> Option<String> {
    None
}
