//! What a file needed remembered (its decoder) for the next time it plays.

use super::*;

/// One rewrite at a time in this process (the switcher's players measure at once), and
/// the file replaced whole by a rename: a rewrite in place lost lines, and a reader
/// could find it empty.
pub(super) static REWRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// [`remember`] on a thread of its own. The file is synced to the disk, which takes
/// seconds on a busy one: the player's own thread, which measured, read no file and took
/// no pause or seek for as long.
pub(super) fn remember_later(key: String, software: bool) {
    let saved = std::thread::Builder::new()
        .name("idn-dec-memory".into())
        .spawn(move || remember(&key, software));
    if let Err(e) = saved {
        // (Measured again the next time: nothing is lost but that.)
        idn_open_protocol::log::log(&format!("player: its decoder isn't remembered: {e}"));
    }
}

pub(super) fn remember(key: &str, software: bool) {
    let _one = REWRITING.lock_ok();
    let Some(p) = memory_path() else { return };
    let lines = std::fs::read_to_string(&p)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            l.trim()
                .strip_prefix(key)
                .is_some_and(|rest| rest.trim().parse::<Remembered>().is_ok())
        })
        .count();
    // Already the one line for it (a file from before kept older lines: rewritten).
    if lines == 1 && remembered(key) == Some(software) {
        return;
    }
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // The key's earlier line replaced, so a measurement again doesn't keep both.
    let which = if software { "software" } else { "hardware" };
    let mut text: String = std::fs::read_to_string(&p)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            l.trim()
                .strip_prefix(key)
                .is_none_or(|rest| rest.trim().parse::<Remembered>().is_err())
        })
        .map(|l| format!("{l}\n"))
        .collect();
    text += &format!("{key} {which}\n");
    let _ = idn_common::fsutil::write_atomic(&p, text.as_bytes());
}

/// The decoder remembered for `key`: `Some(true)` software, `Some(false)` hardware (the
/// last line for it counts).
pub(super) fn remembered(key: &str) -> Option<bool> {
    let text = std::fs::read_to_string(memory_path()?).ok()?;
    text.lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix(key)?
                .trim()
                .parse::<Remembered>()
                .ok()
        })
        .next_back()
        .map(|r| r.0)
}

/// The per-machine memory of the decoder measured best for a codec, size, rate and bit
/// rate: one `v4 codec WxH Nfps ≤NM [10bit] software|hardware` per line in the library's state
/// directory (Windows included: `%LOCALAPPDATA%`).
pub(super) fn memory_path() -> Option<std::path::PathBuf> {
    Some(idn_common::paths::state_dir_or_temp().join("decoders.txt"))
}

/// The bit rate in Mbit/s rounded up to a power of two (`≤64M`; `?M` unstated): how hard
/// the pictures are to decode depends on it (a grainy 4K30 H.264 file the GPU couldn't
/// keep up with had sent an ordinary 4K30 camera file to software decoding).
/// `v4`: chosen by CPU as well as lateness (a 4K30 H.264 file went to
/// software decoding, 151% of a core against 121% on the GPU); lines before it
/// (`v3`: by lateness only, since pictures above 1080p are read from the mapped surface;
/// `v2`: since the receive side's faster download, perf queue 1; before that, without
/// the frame rate in the key, a 4K60 measurement moved 4K30 files to software decoding
/// at 2.5 times the CPU) are ignored.
/// Pictures sent in 10 bits (`ten_bit` and the file's own depth, [`sent_bits`]) have lines
/// of their own, ending in `10bit`: they cost more to bring down and make ready.
pub(super) fn decoder_key(s: &StreamInfo, ten_bit: bool) -> String {
    let fps = s.frame_rate.0 as f64 / s.frame_rate.1.max(1) as f64;
    let mbit = s.params.bit_rate() as f64 / 1e6;
    let rate = if mbit > 0.0 {
        format!("≤{}M", (mbit.ceil() as u64).max(1).next_power_of_two())
    } else {
        "?M".to_owned()
    };
    let deep = match sent_bits(crate::ffi::pix_fmt(s.pix_fmt), ten_bit) {
        10 => " 10bit",
        _ => "",
    };
    format!(
        "v4 {} {}x{} {}fps {rate}{deep}",
        codec_name(s.codec_id),
        s.width,
        s.height,
        fps.round() as i64
    )
}

impl std::str::FromStr for Remembered {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "software" => Ok(Remembered(true)),
            "hardware" => Ok(Remembered(false)),
            _ => Err(()),
        }
    }
}
