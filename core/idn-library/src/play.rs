//! A recording played in a web browser (docs/MEDIA-API.md, "Playing a recording in a
//! browser"): the library describes a finished recording for the browser's player
//! ([`kinds::RECORDING_PLAY`]) and serves its sound a segment at a time over HTTP, on the
//! links it gives anyway (by a token, as a play link), so a page plays every track of a
//! 64-track service at once, or its mix, without fetching any file whole.
//!
//! - **The grid**: the recording is cut into segments of [`PlaySettings::segment_ms`]
//!   (whole milliseconds) from its start; segment `i` is `[i × segment, (i + 1) ×
//!   segment)`, the last one ending at the recording's end. Every track and the mix are
//!   cut at the same 48 kHz samples, so they stay sample-locked in the player.
//! - **A segment**: one Ogg Opus stream of its own (its `OpusHead` and `OpusTags`) that
//!   decodes by itself to exactly that stretch. The coding starts
//!   [`PlaySettings::preroll_ms`] before it (the sound before it, silence before the
//!   recording's start) so the decoder has settled; the header's pre-skip drops that and
//!   the encoder's look-ahead, and the last page's granule position ends it at its last
//!   sample. A mono track is a mono stream, a stereo one stereo, the mix stereo.
//! - **The mix**: the newest whole-length mixdown of the recording's main mix in the
//!   library's `Exports/` (an offline desk's `render` stored in the library, as WAV, not
//!   through an edit list), else every track summed at unity (mono tracks on both sides)
//!   with a soft clip above −1 dB.
//! - **Waveforms**: each track's `.peaks` file reduced to the density asked
//!   ([`kinds::RECORDING_PEAKS`], or the links); the mix's is the widest of its tracks'.
//! - **Made once, kept a while**: segments are coded on a few threads of their own below
//!   normal priority, once however many ask, and kept on the library's disk
//!   ([`CACHE_DIR`]) up to a size, the least lately used going first ([`cache`]).
//! - **Versions**: a segment's link names the recording's version, worked out from its
//!   track files (names, sizes, times), its mixdown and the settings that shape the
//!   sound, so a link's answer never changes and is cached by the browser; another
//!   version is another link.
//!
//! A recording still being made, or a copy of one still coming in, is refused
//! ([`GROWING`], [`FETCHING`]): what exists so far is not played. An archived recording
//! plays from the library's bucket, its tracks read a range at a time.

mod cache;
pub(crate) mod source;
#[cfg(test)]
mod tests;

pub(crate) use cache::Miss;
use cache::{Cache, Limits};
use source::{Bytes, OUT_RATE, Source};

use crate::kinds;
use crate::server::{LibraryServer, refuse_unknown_fields};
use idn_common::code::LIBRARY_CLOSING;
use idn_common::sync::{LockOk as _, RwLockOk as _};
use idn_voice_audio::{Encoder, EncoderConfig, ogg, soft_clip};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Where the segments are kept, in the library's [`crate::META_DIR`].
pub const CACHE_DIR: &str = "play-cache";
/// What a recording still being made is refused with.
pub const GROWING: &str = "a recording still being made: it plays in a browser once it is finished (stop the recording first)";
/// What a copy of a recording still coming in is refused with.
pub const FETCHING: &str =
    "a copy of the recording still coming in: it plays in a browser once all of it is here";
/// The folder of the library a desk's mixdowns stored in it go to (`render` with
/// `store: "library"`), and the file each export's folder describes it in.
pub const EXPORTS: &str = "Exports";
const EXPORT_ABOUT: &str = "export.json";
/// The vendor the segments' `OpusTags` name.
const VENDOR: &str = "idn-library";
/// Opus frames of 20 ms at 48 kHz.
const FRAME: usize = 960;
/// Samples a millisecond at 48 kHz.
const PER_MS: u64 = 48;
/// Changed whenever segments are made differently, so none made before is served for a
/// version made now.
const MAKING: u32 = 1;
/// Exports' folders looked into for a recording's mixdown, at most.
const EXPORTS_LOOKED: usize = 4096;
/// A `.peaks` file read, at most (bytes): a day of a 96 kHz track is about 65 MB.
const PEAKS_FILE_MOST: u64 = 128 << 20;
/// Waveform pairs one answer gives at most: within the site channel's payload as base64.
pub const PEAKS_MOST: u64 = 4_000_000;
/// Tokens given out kept at most (each a recording's description).
const TOKENS_MOST: usize = 1024;
/// A recording's markers read at most.
const MARKERS_MOST: usize = 2000;

/// The segments' length, ms.
pub const SEGMENT_MS: RangeInclusive<u32> = 1_000..=60_000;
/// The sound coded before a segment's start, ms (80 at least: Opus's decoder settles in
/// that).
pub const PREROLL_MS: RangeInclusive<u32> = 80..=1_000;
/// A mono stream's bitrate, kbit/s.
pub const KBPS_MONO: RangeInclusive<u32> = 16..=256;
/// A stereo stream's bitrate, kbit/s.
pub const KBPS_STEREO: RangeInclusive<u32> = 24..=510;
/// The segments kept on the disk, at most (MB).
pub const CACHE_MB: RangeInclusive<u64> = 64..=1_000_000;
/// Days a segment unused is kept.
pub const CACHE_DAYS: RangeInclusive<u32> = 1..=365;
/// Segments coded at once.
pub const ENCODES: RangeInclusive<u32> = 1..=64;
/// How long an ask waits for its segment to be coded (s).
pub const WAIT_S: RangeInclusive<u32> = 5..=600;
/// Waveform pairs a second.
pub const PER_S: RangeInclusive<u32> = 1..=1_000;

/// How recordings are played in a browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaySettings {
    /// The segments' length, ms (default 10 000; [`SEGMENT_MS`]).
    pub segment_ms: u32,
    /// The sound coded before each segment's start and dropped by its decoder, ms
    /// (default 80; [`PREROLL_MS`]).
    pub preroll_ms: u32,
    /// A mono track's stream, kbit/s (default 64; [`KBPS_MONO`]).
    pub kbps_mono: u32,
    /// A stereo track's and the mix's stream, kbit/s (default 96; [`KBPS_STEREO`]).
    pub kbps_stereo: u32,
    /// The segments kept on the library's disk, at most (MB; default 2000;
    /// [`CACHE_MB`]).
    pub cache_mb: u64,
    /// Days a segment unused is kept (default 30; [`CACHE_DAYS`]).
    pub cache_days: u32,
    /// Segments coded at once (default half the machine's CPUs, 2 at least; [`ENCODES`]).
    pub encodes: u32,
    /// How long an ask waits for its segment, s (default 60; [`WAIT_S`]): then answered
    /// busy (`503`, ask again).
    pub wait_s: u32,
    /// Waveform pairs a second when an ask names none (default 100; [`PER_S`]).
    pub per_s: u32,
}

impl Default for PlaySettings {
    fn default() -> PlaySettings {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        PlaySettings {
            segment_ms: 10_000,
            preroll_ms: 80,
            kbps_mono: 64,
            kbps_stereo: 96,
            cache_mb: 2_000,
            cache_days: 30,
            encodes: u32::try_from(cpus / 2)
                .unwrap_or(2)
                .clamp(2, *ENCODES.end()),
            wait_s: 60,
            per_s: 100,
        }
    }
}

impl PlaySettings {
    /// Why not, when one is out of its range.
    pub fn check(&self) -> Result<(), String> {
        fn within<T: PartialOrd + std::fmt::Display>(
            name: &str,
            v: T,
            r: &RangeInclusive<T>,
        ) -> Result<(), String> {
            if r.contains(&v) {
                Ok(())
            } else {
                Err(format!("{name}: {} to {}, not {v}", r.start(), r.end()))
            }
        }
        within("segment_ms", self.segment_ms, &SEGMENT_MS)?;
        within("preroll_ms", self.preroll_ms, &PREROLL_MS)?;
        within("kbps_mono", self.kbps_mono, &KBPS_MONO)?;
        within("kbps_stereo", self.kbps_stereo, &KBPS_STEREO)?;
        within("cache_mb", self.cache_mb, &CACHE_MB)?;
        within("cache_days", self.cache_days, &CACHE_DAYS)?;
        within("encodes", self.encodes, &ENCODES)?;
        within("wait_s", self.wait_s, &WAIT_S)?;
        within("per_s", self.per_s, &PER_S)
    }

    pub fn to_json(&self) -> Value {
        json!({"segment_ms": self.segment_ms, "preroll_ms": self.preroll_ms,
            "kbps_mono": self.kbps_mono, "kbps_stereo": self.kbps_stereo,
            "cache_mb": self.cache_mb, "cache_days": self.cache_days,
            "encodes": self.encodes, "wait_s": self.wait_s, "per_s": self.per_s})
    }

    /// The settings the environment gives (the IDN Node's library), the defaults for
    /// those it doesn't: `IDN_LIBRARY_PLAY_SEGMENT_MS`, `_PREROLL_MS`, `_KBPS_MONO`,
    /// `_KBPS_STEREO`, `_CACHE_MB`, `_CACHE_DAYS`, `_ENCODES`, `_WAIT_S`, `_PER_S`. A
    /// number that can't be read is refused naming its variable, one out of its range
    /// naming its setting.
    pub fn from_env() -> Result<PlaySettings, String> {
        fn number<T: std::str::FromStr>(name: &str) -> Result<Option<T>, String> {
            idn_common::switches::value(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .map(|v| {
                    v.parse::<T>()
                        .map_err(|_| format!("{name}: a whole number, not {v:?}"))
                })
                .transpose()
        }
        let mut s = PlaySettings::default();
        if let Some(n) = number("IDN_LIBRARY_PLAY_SEGMENT_MS")? {
            s.segment_ms = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_PREROLL_MS")? {
            s.preroll_ms = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_KBPS_MONO")? {
            s.kbps_mono = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_KBPS_STEREO")? {
            s.kbps_stereo = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_CACHE_MB")? {
            s.cache_mb = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_CACHE_DAYS")? {
            s.cache_days = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_ENCODES")? {
            s.encodes = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_WAIT_S")? {
            s.wait_s = n;
        }
        if let Some(n) = number("IDN_LIBRARY_PLAY_PER_S")? {
            s.per_s = n;
        }
        s.check()?;
        Ok(s)
    }

    fn limits(&self) -> Limits {
        Limits {
            bytes: self.cache_mb.saturating_mul(1_000_000),
            days: self.cache_days,
        }
    }

    /// What of them shapes the sound (a version's part).
    fn sound_key(&self) -> String {
        format!(
            "{MAKING}/{}/{}/{}/{}",
            self.segment_ms, self.preroll_ms, self.kbps_mono, self.kbps_stereo
        )
    }
}

/// What is played: a track (its place in the recording's manifest) or the mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    Track(usize),
    Mix,
}

impl Pick {
    fn parse(s: &str) -> Option<Pick> {
        if s == "mix" {
            return Some(Pick::Mix);
        }
        // (Digits only: no sign, no space.)
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse().ok().map(Pick::Track))
            .flatten()
    }

    fn of(v: &Value) -> Option<Pick> {
        match v {
            Value::String(s) => Pick::parse(s),
            Value::Number(n) => n
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .map(Pick::Track),
            _ => None,
        }
    }

    fn name(self) -> String {
        match self {
            Pick::Track(k) => k.to_string(),
            Pick::Mix => "mix".into(),
        }
    }
}

/// A track of a recording as it is played.
pub(crate) struct Track {
    /// Its place in the manifest (its id for the player).
    pub(crate) k: usize,
    pub(crate) name: String,
    /// 1 or 2.
    pub(crate) channels: usize,
    pub(crate) source: Source,
    /// Its waveform data's file, when there is one.
    pub(crate) peaks: Option<PathBuf>,
}

/// The mix as it is played.
pub(crate) enum Mix {
    /// A mixdown of the recording in the library (its path there).
    Mixdown { path: String, source: Source },
    /// The tracks summed.
    Sum,
}

/// A recording opened to be played: everything a segment needs, read once.
pub(crate) struct Session {
    /// The item's own id, its version, its folder's name.
    pub(crate) id: String,
    pub(crate) ver: String,
    pub(crate) name: String,
    /// Its rate (as recorded) and length (ms, rounded up).
    pub(crate) rate: u32,
    pub(crate) duration_ms: u64,
    /// The settings it was opened with.
    pub(crate) set: PlaySettings,
    pub(crate) tracks: Vec<Track>,
    /// The manifest's tracks whose files aren't there (left out).
    pub(crate) missing: Vec<String>,
    pub(crate) mix: Mix,
    /// In the player's form: `[{id, kind, atMs, text}]`.
    pub(crate) markers: Vec<Value>,
}

impl Session {
    fn track(&self, k: usize) -> Option<&Track> {
        self.tracks.iter().find(|t| t.k == k)
    }

    /// The channels of what `pick` plays.
    pub(crate) fn channels(&self, pick: Pick) -> Option<usize> {
        match pick {
            Pick::Track(k) => self.track(k).map(|t| t.channels),
            Pick::Mix => Some(match &self.mix {
                Mix::Mixdown { source, .. } => usize::from(source.channels).min(2),
                Mix::Sum => 2,
            }),
        }
    }

    /// The segments on the grid.
    pub(crate) fn segments(&self) -> u64 {
        self.duration_ms.div_ceil(u64::from(self.set.segment_ms))
    }

    /// Samples `from..from + count` at 48 kHz of what `pick` plays, as `channels`
    /// planes.
    pub(crate) fn sound(
        &self,
        pick: Pick,
        from: i64,
        count: usize,
        channels: usize,
    ) -> Result<Vec<Vec<f32>>, String> {
        let read = |s: &Source| {
            let mut planes = s
                .read48(from, count, channels)
                .map_err(|e| format!("{READING}: {e}"))?;
            // (A float file of another program's may hold samples that are no numbers: in
            // the mix they were every track's.)
            for p in &mut planes {
                idn_common::pcm::clean(p);
            }
            Ok::<_, String>(planes)
        };
        match pick {
            Pick::Track(k) => read(&self.track(k).ok_or("no such track")?.source),
            Pick::Mix => match &self.mix {
                Mix::Mixdown { source, .. } => read(source),
                Mix::Sum => {
                    let mut sum = vec![vec![0f32; count]; channels];
                    for t in &self.tracks {
                        for (s, p) in sum.iter_mut().zip(read(&t.source)?) {
                            for (a, b) in s.iter_mut().zip(p) {
                                *a += b;
                            }
                        }
                    }
                    // (Unity: many loud tracks go past full scale; bent back softly, the
                    // same for every sample wherever its segment starts.)
                    for s in &mut sum {
                        soft_clip(s);
                    }
                    Ok(sum)
                }
            },
        }
    }

    /// The description the browser's player loads (`RecordingPlayer.load`), its links
    /// under `base` (`…/lib/TOKEN/VERSION`), waveforms at `per_s`.
    fn describe(&self, base: &str, mode: &str, per_s: u32, expires: u64) -> Value {
        let tracks: Vec<Value> = self
            .tracks
            .iter()
            .map(|t| {
                json!({"id": t.k, "name": t.name, "channels": t.channels,
                    "peaksUrl": t.peaks.as_ref().map(|_| format!("{base}/{}/peaks?per_s={per_s}", t.k))})
            })
            .collect();
        let mut mix = json!({"channels": self.channels(Pick::Mix), "peaksUrl":
            self.tracks.iter().any(|t| t.peaks.is_some()).then(|| format!("{base}/mix/peaks?per_s={per_s}"))});
        match &self.mix {
            Mix::Mixdown { path, .. } => {
                mix["source"] = json!("mixdown");
                mix["path"] = json!(path);
            }
            Mix::Sum => mix["source"] = json!("sum"),
        }
        json!({
            "id": self.id, "version": self.ver, "name": self.name, "mode": mode,
            "durationMs": self.duration_ms, "segmentMs": self.set.segment_ms,
            "segments": self.segments(), "sampleRate": OUT_RATE, "rate": self.rate,
            "mix": mix, "tracks": tracks, "missing": self.missing, "markers": self.markers,
            "urls": {
                "segment": format!("{base}/{{track}}/{{index}}.opus"),
                "peaks": format!("{base}/{{track}}/peaks?per_s={per_s}"),
                "description": format!("{base}/recording.json"),
            },
            "expires": expires,
        })
    }
}

/// Segment `index` of what `pick` plays in `s`, as one Ogg Opus stream that decodes by
/// itself to exactly that stretch (the module's notes).
pub(crate) fn make_segment(s: &Session, pick: Pick, index: u64) -> Result<Vec<u8>, String> {
    let seg = u64::from(s.set.segment_ms);
    let from_ms = index.saturating_mul(seg);
    let to_ms = index
        .saturating_add(1)
        .saturating_mul(seg)
        .min(s.duration_ms);
    if from_ms >= to_ms {
        return Err("no such segment".into());
    }
    let channels = s.channels(pick).ok_or("no such track")?;
    let (a, b) = (from_ms * PER_MS, to_ms * PER_MS);
    let pre = u64::from(s.set.preroll_ms) * PER_MS;
    let kbps = if channels == 2 {
        s.set.kbps_stereo
    } else {
        s.set.kbps_mono
    };
    let coding = |e: std::io::Error| format!("coding the segment: {e}");
    let mut enc = Encoder::new(EncoderConfig::music(channels == 2, kbps)).map_err(coding)?;
    let look = enc.look_ahead() as u64;
    // Enough whole frames to carry the pre-roll, the stretch and the encoder's look-ahead
    // (what follows the stretch fills the last frame, and is trimmed by the end).
    let frames = (pre + (b - a) + look).div_ceil(FRAME as u64) as usize;
    let start = a as i64 - pre as i64;
    let planes = s.sound(pick, start, frames * FRAME, channels)?;
    let mut pcm = vec![0f32; FRAME * channels];
    let mut packets = Vec::with_capacity(frames);
    for f in 0..frames {
        for i in 0..FRAME {
            for (c, p) in planes.iter().enumerate() {
                pcm[i * channels + c] = p[f * FRAME + i];
            }
        }
        packets.push((enc.encode(&pcm).map_err(coding)?.to_vec(), FRAME as u32));
    }
    let pre_skip = u16::try_from(look + pre).map_err(|_| "a pre-roll too long".to_owned())?;
    let serial = {
        let h = Sha256::digest(format!("{}/{}/{index}", s.ver, pick.name()).as_bytes());
        u32::from_le_bytes([h[0], h[1], h[2], h[3]])
    };
    ogg::stream(
        channels as u8,
        pre_skip,
        serial,
        VENDOR,
        &packets,
        look + pre + (b - a),
    )
    .map_err(|e| e.to_string())
}

/// `pairs` (a `.peaks` file's: low, high per `per` samples at `rate`) reduced to `per_s`
/// a second for `buckets` of them: bucket `k` the lowest low and highest high of the
/// pairs its time `[k, k + 1) / per_s` touches; past the pairs, silence.
pub(crate) fn reduce_peaks(pairs: &[u8], rate: u32, per: u32, per_s: u32, buckets: u64) -> Vec<u8> {
    let n = pairs.len() / 2;
    let den = u128::from(per_s.max(1)) * u128::from(per.max(1));
    let mut out = Vec::with_capacity(usize::try_from(buckets * 2).unwrap_or(0));
    let (mut lo, mut hi) = (Vec::with_capacity(1), Vec::with_capacity(1));
    for k in 0..buckets {
        let a = (u128::from(k) * u128::from(rate) / den) as usize;
        let b = (u128::from(k + 1) * u128::from(rate)).div_ceil(den) as usize;
        let b = b.max(a + 1).min(n);
        if a >= n {
            out.extend_from_slice(&[0, 0]);
            continue;
        }
        lo.clear();
        hi.clear();
        idn_dsp::peaks::reduce(&pairs[2 * a..2 * b], b - a, &mut lo, &mut hi);
        out.push(lo[0] as u8);
        out.push(hi[0] as u8);
    }
    out
}

/// A `.peaks` file ([`idn_dsp::peaks::Head`], then the pairs) as (rate, samples a pair,
/// pairs).
fn read_peaks(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    let b = idn_common::fsutil::read_capped(path, PEAKS_FILE_MOST)
        .map_err(|e| format!("the waveform data: {e}"))?;
    let head = idn_dsp::peaks::Head::parse(&b).ok_or("the waveform data: not a peaks file")?;
    let mut pairs = b[idn_dsp::peaks::Head::LEN..].to_vec();
    pairs.truncate(pairs.len() / 2 * 2);
    Ok((head.rate, head.per, pairs))
}

/// The waveform of what `pick` plays in `s` at `per_s` pairs a second: `{"per_s",
/// "pairs"}` (`"of": "tracks"` for the mix: the widest of its tracks'). Given up once `stop`
/// is set.
pub(crate) fn peaks(
    s: &Session,
    pick: Pick,
    per_s: u32,
    stop: &AtomicBool,
) -> Result<Value, String> {
    if !PER_S.contains(&per_s) {
        return Err(format!(
            "per_s: {} to {}, not {per_s}",
            PER_S.start(),
            PER_S.end()
        ));
    }
    let buckets = s
        .duration_ms
        .saturating_mul(u64::from(per_s))
        .div_ceil(1000);
    if buckets > PEAKS_MOST {
        return Err(format!(
            "per_s: {buckets} pairs for this recording, more than one answer gives ({PEAKS_MOST}): ask fewer a second"
        ));
    }
    let of = |t: &Track| -> Result<Vec<u8>, String> {
        let path = t.peaks.as_ref().ok_or("no waveform data for this track")?;
        let (rate, per, pairs) = read_peaks(path)?;
        Ok(reduce_peaks(&pairs, rate, per, per_s, buckets))
    };
    match pick {
        Pick::Track(k) => {
            let t = s.track(k).ok_or("no such track")?;
            Ok(json!({"per_s": per_s, "pairs": idn_common::text::base64(of(t)?)}))
        }
        Pick::Mix => {
            let mut wide: Option<Vec<u8>> = None;
            for t in s.tracks.iter().filter(|t| t.peaks.is_some()) {
                if stop.load(Ordering::Relaxed) {
                    return Err(LIBRARY_CLOSING.into());
                }
                let Ok(p) = of(t) else { continue };
                match &mut wide {
                    None => wide = Some(p),
                    Some(w) => {
                        let (w, p) = (w.as_chunks_mut::<2>().0, p.as_chunks::<2>().0);
                        for (pair, q) in w.iter_mut().zip(p) {
                            pair[0] = (pair[0] as i8).min(q[0] as i8) as u8;
                            pair[1] = (pair[1] as i8).max(q[1] as i8) as u8;
                        }
                    }
                }
            }
            let w = wide.ok_or("no waveform data for any track")?;
            Ok(json!({"per_s": per_s, "pairs": idn_common::text::base64(w), "of": "tracks"}))
        }
    }
}

/// A recording's markers (its `markers.json`) in the player's form: `{id, kind, atMs,
/// text}`, `atMs` from its sample at `rate` (the file's own when it says one).
fn markers_of(dir: &Path, rate: u32) -> Vec<Value> {
    let v: Value = idn_common::fsutil::read_capped(
        &dir.join(crate::recording::MARKERS),
        crate::recording::MARKERS_MAX,
    )
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or(Value::Null);
    let rate = v["rate"]
        .as_u64()
        .filter(|r| *r > 0)
        .unwrap_or(u64::from(rate.max(1)));
    v["markers"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MARKERS_MOST)
        .filter_map(|m| {
            let at_ms = match m["at_samples"].as_u64() {
                Some(n) => n as f64 * 1000.0 / rate as f64,
                None => m["at_s"].as_f64()? * 1000.0,
            };
            Some(json!({"id": m["id"], "kind": m["kind"], "atMs": at_ms, "text": m["name"]}))
        })
        .collect()
}

/// What a track's files are, read without their sound: each part's name, whether it is
/// in the bucket, and its stamp (bytes, time).
struct PlanPart {
    file: String,
    archived: bool,
    size: u64,
    mtime: u64,
}

struct PlanTrack {
    k: usize,
    name: String,
    file: String,
    parts: Vec<PlanPart>,
}

/// How the error of a recording's sound that can't be read starts.
const READING: &str = "reading the recording";

/// A recording as it is now, its sound not read: enough to know its version.
struct Plan {
    id: String,
    dir: PathBuf,
    name: String,
    rate: u32,
    tracks: Vec<PlanTrack>,
    missing: Vec<String>,
    /// The mixdown: its library path, its file, and the end it was made to (s).
    mixdown: Option<(String, PathBuf, f64)>,
    set: PlaySettings,
    ver: String,
}

/// A recording's mixdown: its library path, its file and the end it was made to (s).
pub(crate) type Mixdown = (String, PathBuf, f64);

/// The mixdowns in a library's exports, by the name of the recording each is of
/// ([`LibraryServer::mixdowns`]).
pub(crate) type Mixdowns = BTreeMap<String, Mixdown>;

/// The newest whole-length WAV mixdown of the main mix of the recording named `name` in
/// the library at `lib` (the module's notes).
fn find_mixdown(lib: &Path, name: &str) -> Option<Mixdown> {
    mixdowns_in(lib, Some(name)).remove(name)
}

/// The newest whole-length WAV mixdown of the main mix of each recording (only of the
/// one named `only`, when given) in the library at `lib`.
fn mixdowns_in(lib: &Path, only: Option<&str>) -> Mixdowns {
    let mut best: BTreeMap<String, (std::time::SystemTime, Mixdown)> = BTreeMap::new();
    for e in std::fs::read_dir(lib.join(EXPORTS))
        .into_iter()
        .flatten()
        .flatten()
        .take(EXPORTS_LOOKED)
    {
        let folder = e.file_name().to_string_lossy().into_owned();
        // (A hidden folder is one still being written.)
        if folder.starts_with('.') || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let about = e.path().join(EXPORT_ABOUT);
        let Some(v) = idn_common::fsutil::read_capped(&about, 1 << 20)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        // (Through an edit list, or from a later place: another timeline than the
        // tracks'.)
        let Some(name) = v["recording"].as_str() else {
            continue;
        };
        if only.is_some_and(|o| o != name)
            || !v["edit"].is_null()
            || v["from_s"].as_f64().is_none_or(|f| f.abs() > 0.001)
        {
            continue;
        }
        let Some(file) = v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["what"] == "main")
            .filter_map(|f| f["file"].as_str())
            .find(|f| crate::recording::plain(f) && f.to_ascii_lowercase().ends_with(".wav"))
        else {
            continue;
        };
        let path = e.path().join(file);
        if !path.is_file() {
            continue;
        }
        let when = std::fs::metadata(&about)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.get(name).is_none_or(|b| when > b.0) {
            best.insert(
                name.to_owned(),
                (
                    when,
                    (
                        format!("{EXPORTS}/{folder}/{file}"),
                        path,
                        v["to_s"].as_f64().unwrap_or(0.0),
                    ),
                ),
            );
        }
    }
    best.into_iter().map(|(n, (_, m))| (n, m)).collect()
}

/// What a recording's mix and tracks are made of now, for its transcripts
/// ([`LibraryServer::sound_keys`]): a short hash of each, changed when its sound may
/// have (a track's files, sizes and times; the mix's mixdown file, or the tracks summed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SoundKeys {
    pub(crate) mix: String,
    pub(crate) tracks: BTreeMap<usize, String>,
}

/// A short hash of `text`.
fn key_of(text: &str) -> String {
    idn_common::hex::hex(&Sha256::digest(text.as_bytes())[..8])
}

/// A token given out: the recording it plays, until when (Unix seconds), and the links'
/// start it was given under.
struct Given {
    session: Arc<Session>,
    until: u64,
    base: String,
}

/// The library's playing of recordings in browsers: its settings, the tokens given out,
/// the segments kept and their coding.
pub(crate) struct Playback {
    set: RwLock<PlaySettings>,
    tokens: Mutex<BTreeMap<String, Given>>,
    cache: Arc<Cache>,
    /// The archive's reads ([`crate::archive::Archive::reads`]): a recording played lately
    /// is not archived meanwhile.
    reads: Arc<Mutex<BTreeMap<String, Instant>>>,
    /// Set once the library closes.
    closing: Arc<AtomicBool>,
}

impl Playback {
    /// For the library at `dir`, noting its reads in `reads`; `closing` is set once it closes.
    pub(crate) fn new(
        dir: &Path,
        reads: Arc<Mutex<BTreeMap<String, Instant>>>,
        closing: Arc<AtomicBool>,
    ) -> Playback {
        let set = PlaySettings::default();
        let cache = Cache::new(
            dir.join(crate::META_DIR).join(CACHE_DIR),
            set.limits(),
            set.encodes as usize,
        );
        Playback {
            set: RwLock::new(set),
            tokens: Mutex::new(BTreeMap::new()),
            cache: Arc::new(cache),
            reads,
            closing,
        }
    }

    /// The library closes: no more coding.
    pub(crate) fn stop(&self) {
        self.cache.pool.stop();
    }

    fn note_read(&self, id: &str) {
        crate::archive::note_read_in(&self.reads, id);
    }

    /// The answer to `r` when its path (`path`, the links' own start taken off:
    /// `/lib/TOKEN/…`) names a token given for a recording's playing; `None` for any
    /// other (a play link's, or none). Under the token: `VERSION/recording.json` (the
    /// description), `VERSION/TRACK/INDEX.opus` (a segment; `TRACK` a track's id or
    /// `mix`), `VERSION/TRACK/peaks?per_s=N` (its waveform). Another version than the
    /// token's, or a segment whose sound can't be read any more (the recording archived
    /// or moved since): `410` (the recording changed: describe it again).
    pub(crate) fn answer(&self, r: &idn_web::Request, path: &str) -> Option<idn_web::Response> {
        use idn_web::Response;
        let rest = path.strip_prefix("/lib/")?;
        let (token, rest) = rest.split_once('/').unwrap_or((rest, ""));
        let (session, base) = {
            let t = self.tokens.lock_ok();
            let g = t.get(token)?;
            if g.until <= idn_common::epoch::secs() {
                return Some(Response::json_err("403 Forbidden", "the link has ended"));
            }
            (g.session.clone(), g.base.clone())
        };
        let cors = |resp: Response| resp.with("Access-Control-Allow-Origin", "*");
        if r.method != "GET" && r.method != "HEAD" {
            return Some(cors(Response::json_err("404 Not Found", "no such link")));
        }
        let (ver, what) = rest.split_once('/').unwrap_or((rest, ""));
        if ver != session.ver {
            return Some(cors(Response::json_err(
                "410 Gone",
                "the recording changed since it was described: ask for it again",
            )));
        }
        let head = r.method == "HEAD";
        let body = |mut resp: Response| {
            if head {
                resp.length = Some(resp.body.len() as u64);
                resp.body.clear();
            }
            cors(resp)
        };
        let per_s = || -> Result<u32, String> {
            match r.param("per_s") {
                None | Some("") => Ok(self.set.read_ok().per_s),
                Some(v) => v
                    .parse()
                    .map_err(|_| format!("per_s: a whole number, not {v:?}")),
            }
        };
        if what == "recording.json" {
            let mode = match r.param("mode") {
                Some("mix") => "mix",
                _ => "tracks",
            };
            let until = self.tokens.lock_ok().get(token).map_or(0, |g| g.until);
            return Some(match per_s() {
                Ok(p) => body(Response::json(
                    session
                        .describe(&format!("{base}/lib/{token}/{ver}"), mode, p, until)
                        .to_string(),
                )),
                Err(e) => cors(Response::json_err("400 Bad Request", &e)),
            });
        }
        let (track, file) = what.split_once('/').unwrap_or(("", ""));
        let Some(pick) = Pick::parse(track).filter(|p| session.channels(*p).is_some()) else {
            return Some(cors(Response::json_err("404 Not Found", "no such track")));
        };
        self.note_read(&session.id);
        if file == "peaks" {
            return Some(
                match per_s().and_then(|p| peaks(&session, pick, p, &self.closing)) {
                    Ok(v) => body(
                        Response::json(v.to_string())
                            .with("Cache-Control", "private, max-age=86400, immutable"),
                    ),
                    Err(e) => cors(Response::json_err("404 Not Found", &e)),
                },
            );
        }
        let index = file
            .strip_suffix(".opus")
            .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|i| i.parse::<u64>().ok())
            .filter(|i| *i < session.segments());
        let Some(index) = index else {
            return Some(cors(Response::json_err("404 Not Found", "no such segment")));
        };
        let tag = format!("\"{}-{}-{index}\"", session.ver, pick.name());
        if r.header("if-none-match") == Some(tag.as_str()) {
            return Some(cors(
                Response::new("304 Not Modified", "audio/ogg", Vec::new())
                    .with("Cache-Control", "private, max-age=86400, immutable")
                    .with("ETag", &tag),
            ));
        }
        let wait = Duration::from_secs(u64::from(self.set.read_ok().wait_s));
        Some(match self.segment(&session, pick, index, wait) {
            Ok(b) => body(
                Response::new("200 OK", "audio/ogg", b.as_slice())
                    .with("Cache-Control", "private, max-age=86400, immutable")
                    .with("ETag", &tag),
            ),
            Err(Miss::Busy) => cors(
                Response::json_err("503 Service Unavailable", "busy coding: ask again shortly")
                    .with("Retry-After", "2"),
            ),
            // Its files can't be read any more (archived, moved or deleted since it was
            // described): the link is out of date, as for another version.
            Err(Miss::Failed(e)) if e.starts_with(READING) => cors(Response::json_err(
                "410 Gone",
                &format!(
                    "the recording's files changed since it was described: ask for it again ({e})"
                ),
            )),
            Err(Miss::Failed(e)) => cors(Response::json_err("500 Internal Server Error", &e)),
        })
    }

    /// Segment `index` of `pick` in `s`: kept, or made once on the coding's threads.
    pub(crate) fn segment(
        &self,
        s: &Arc<Session>,
        pick: Pick,
        index: u64,
        wait: Duration,
    ) -> Result<Arc<Vec<u8>>, Miss> {
        let key = format!("{}-{}-{index}", s.ver, pick.name());
        let s = s.clone();
        self.cache
            .get(&key, wait, move || make_segment(&s, pick, index))
    }

    /// A token for `session` under `base`: one given already for its version that has
    /// half its life or more left, else a new one. (token, until).
    fn token_for(&self, session: Arc<Session>, base: &str) -> (String, u64, Arc<Session>) {
        let now = idn_common::epoch::secs();
        let life = crate::LINK_LIFE.as_secs();
        let mut t = self.tokens.lock_ok();
        t.retain(|_, g| g.until > now);
        if let Some((tok, g)) = t.iter().find(|(_, g)| {
            g.session.ver == session.ver && g.base == base && g.until > now + life / 2
        }) {
            return (tok.clone(), g.until, g.session.clone());
        }
        if t.len() >= TOKENS_MOST {
            // (The one ending soonest let go of.)
            if let Some(k) = t
                .iter()
                .min_by_key(|(_, g)| g.until)
                .map(|(k, _)| k.clone())
            {
                t.remove(&k);
            }
        }
        let token = idn_open_protocol::random::token_hex(16);
        let until = now + life;
        t.insert(
            token.clone(),
            Given {
                session: session.clone(),
                until,
                base: base.to_owned(),
            },
        );
        (token, until, session)
    }

    /// A session given out already for version `ver`.
    fn session_of(&self, ver: &str) -> Option<Arc<Session>> {
        self.tokens
            .lock_ok()
            .values()
            .find(|g| g.session.ver == ver)
            .map(|g| g.session.clone())
    }
}

impl LibraryServer {
    /// How recordings are played in browsers from now ([`PlaySettings`]): checked first.
    /// Descriptions given before keep theirs; a change to what shapes the sound makes a
    /// new version (segments made again).
    pub fn set_play_settings(&self, s: PlaySettings) -> Result<(), String> {
        s.check()?;
        self.playback
            .cache
            .set_limits(s.limits(), s.encodes as usize);
        *self.playback.set.write_ok() = s;
        Ok(())
    }

    /// How recordings are played in browsers now.
    pub fn play_settings(&self) -> PlaySettings {
        self.playback.set.read_ok().clone()
    }

    /// The answer to a links' request `r` (its path `/lib/TOKEN/…`, as a host's own links'
    /// server receives it) when it is for a recording played in a browser
    /// ([`kinds::RECORDING_PLAY`]'s links); `None` for any other. A host that serves the
    /// library's links itself (the IDN Node) asks this for a token it didn't give.
    pub fn play_answer(&self, r: &idn_web::Request) -> Option<idn_web::Response> {
        self.playback.answer(r, &r.path)
    }

    /// [`kinds::RECORDING_PLAY`]: `{"id", "mode"?, "per_s"?}` → recording `id` described
    /// for a browser's player, its links under `base` (`http://HOST:PORT` as the links'
    /// server is reached): `{"id", "version", "name", "mode", "durationMs", "segmentMs",
    /// "segments", "sampleRate", "rate", "mix": {"channels", "source", "path"?,
    /// "peaksUrl"}, "tracks": [{"id", "name", "channels", "peaksUrl"}], "missing",
    /// "markers": [{"id", "kind", "atMs", "text"}], "urls": {"segment", "peaks",
    /// "description"}, "expires"}`. `mode` `"tracks"` (the default) or `"mix"`, as the
    /// player's `load` takes it; `per_s` the waveforms' density in their links.
    pub fn recording_play(&self, v: &Value, base: &str) -> Result<Value, String> {
        refuse_unknown_fields(kinds::RECORDING_PLAY, v, &["id", "mode", "per_s"])?;
        let mode = match v["mode"].as_str() {
            None => "tracks",
            Some(m @ ("tracks" | "mix")) => m,
            Some(m) => return Err(format!("mode: tracks or mix, not {m:?}")),
        };
        let per_s = self.per_s_of(v)?;
        let id = v["id"].as_str().unwrap_or("");
        let (session, _) = self.play_session(id)?;
        let base = base.trim_end_matches('/');
        let (token, until, session) = self.playback.token_for(session, base);
        self.note_used(id);
        Ok(session.describe(
            &format!("{base}/lib/{token}/{}", session.ver),
            mode,
            per_s,
            until,
        ))
    }

    /// [`kinds::RECORDING_PEAKS`]: `{"id", "track": N | "mix", "per_s"?}` → `{"per_s",
    /// "pairs"}` (the mix's: `"of": "tracks"`, the widest of its tracks').
    pub fn recording_peaks(&self, v: &Value) -> Result<Value, String> {
        refuse_unknown_fields(kinds::RECORDING_PEAKS, v, &["id", "track", "per_s"])?;
        let per_s = self.per_s_of(v)?;
        let pick = Pick::of(&v["track"]).ok_or("track: a track's id (a number) or \"mix\"")?;
        let (session, _) = self.play_session(v["id"].as_str().unwrap_or(""))?;
        if session.channels(pick).is_none() {
            return Err("no such track".into());
        }
        peaks(&session, pick, per_s, &self.work.stop)
    }

    fn per_s_of(&self, v: &Value) -> Result<u32, String> {
        match &v["per_s"] {
            Value::Null => Ok(self.playback.set.read_ok().per_s),
            x => x
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| PER_S.contains(n))
                .ok_or_else(|| format!("per_s: {} to {}", PER_S.start(), PER_S.end())),
        }
    }

    /// Recording `id` opened to be played (one opened already for its version reused):
    /// the session, and whether it is new.
    pub(crate) fn play_session(&self, id: &str) -> Result<(Arc<Session>, bool), String> {
        let plan = self.play_plan(id)?;
        self.playback.note_read(&plan.id);
        if let Some(s) = self.playback.session_of(&plan.ver) {
            return Ok((s, false));
        }
        self.play_open(plan).map(|s| (Arc::new(s), true))
    }

    /// The mixdowns in the library's exports now, by recording name (for
    /// [`sound_keys`](Self::sound_keys) of many recordings, the exports looked at once).
    pub(crate) fn mixdowns(&self) -> Mixdowns {
        mixdowns_in(&self.dir, None)
    }

    /// What recording `id`'s mix and tracks are made of now ([`SoundKeys`]; the
    /// recording's mixdown from `mixdowns` when given, else looked for): refused as
    /// [`play_session`](Self::play_session) refuses. Times in seconds, so an archived
    /// track (its times kept in seconds) keeps its keys.
    pub(crate) fn sound_keys(
        &self,
        id: &str,
        mixdowns: Option<&Mixdowns>,
    ) -> Result<SoundKeys, String> {
        let plan = match mixdowns {
            Some(m) => self.play_plan_with(id, |name| m.get(name).cloned())?,
            None => self.play_plan(id)?,
        };
        let mut tracks = BTreeMap::new();
        let mut sum = String::from("sum\n");
        for t in &plan.tracks {
            let mut text = String::new();
            for p in &t.parts {
                let secs = if p.archived { p.mtime } else { p.mtime / 1000 };
                text.push_str(&format!("{}\t{}\t{secs}\n", p.file, p.size));
            }
            sum.push_str(&format!("{}\n{text}", t.k));
            tracks.insert(t.k, key_of(&text));
        }
        let mix = match &plan.mixdown {
            Some((path, file, _)) => {
                let (size, secs) = std::fs::metadata(file)
                    .map_or((0, 0), |m| (m.len(), crate::index::mtime_of(&m)));
                key_of(&format!("mixdown\t{path}\t{size}\t{secs}"))
            }
            None => key_of(&sum),
        };
        Ok(SoundKeys { mix, tracks })
    }

    /// What recording `id` is made of now, its sound not read ([`Plan`]).
    fn play_plan(&self, id: &str) -> Result<Plan, String> {
        self.play_plan_with(id, |name| find_mixdown(&self.dir, name))
    }

    /// [`play_plan`](Self::play_plan), the recording's mixdown found by `mixdown` (from
    /// the recording's name).
    fn play_plan_with(
        &self,
        id: &str,
        mixdown: impl FnOnce(&str) -> Option<Mixdown>,
    ) -> Result<Plan, String> {
        use crate::recording as rec;
        let dir = self.recording_dir(id)?;
        if rec::whole_seconds(&dir).is_some() {
            return Err(FETCHING.into());
        }
        if rec::growing(&dir) {
            return Err(GROWING.into());
        }
        let (real, archived) = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            let files: BTreeMap<String, (u64, u64)> = e
                .archived
                .iter()
                .flat_map(|a| a.files.iter())
                .map(|f| (f.file.clone(), (f.size, f.mtime)))
                .collect();
            (e.id.clone(), files)
        };
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let manifest = rec::RecordingFolder::new(&dir)
            .manifest()
            .map_err(|_| "the recording's manifest can't be read")?;
        let rate = manifest.rate().unwrap_or(0);
        let set = self.play_settings();
        let mut tracks = Vec::new();
        let mut missing = Vec::new();
        for (k, t) in manifest.tracks().take(rec::TRACKS_MAX).enumerate() {
            let label = t.name().unwrap_or("").to_owned();
            let Some(file) = t.file() else {
                missing.push(label);
                continue;
            };
            let there = |f: &str| archived.contains_key(f) || dir.join(f).is_file();
            if !there(file) {
                missing.push(label);
                continue;
            }
            let parts = rec::parts_where(file, there)
                .into_iter()
                .map(|f| match archived.get(&f) {
                    Some(&(size, mtime)) => PlanPart {
                        file: f,
                        archived: true,
                        size,
                        mtime,
                    },
                    None => {
                        let (size, mtime) = rec::stamp(&dir, &f).unwrap_or((0, 0));
                        PlanPart {
                            file: f,
                            archived: false,
                            size,
                            mtime,
                        }
                    }
                })
                .collect();
            tracks.push(PlanTrack {
                k,
                name: label,
                file: file.to_owned(),
                parts,
            });
        }
        if tracks.is_empty() {
            return Err("a recording with no track files to play".into());
        }
        let mixdown = mixdown(&name);
        // Its version: what shapes its segments' sound.
        let mut h = Sha256::new();
        h.update(format!("{real}\n{}\n", set.sound_key()).as_bytes());
        for t in &tracks {
            for p in &t.parts {
                h.update(format!("{}\t{}\t{}\t{}\n", t.k, p.file, p.size, p.mtime).as_bytes());
            }
        }
        if let Some((path, file, _)) = &mixdown {
            let (size, mtime) =
                std::fs::metadata(file).map_or((0, 0), |m| (m.len(), crate::index::mtime_of(&m)));
            h.update(format!("mix\t{path}\t{size}\t{mtime}\n").as_bytes());
        }
        let ver = idn_common::hex::hex(&h.finalize()[..8]);
        Ok(Plan {
            id: real,
            dir,
            name,
            rate,
            tracks,
            missing,
            mixdown,
            set,
            ver,
        })
    }

    /// Recording `plan` opened: its files' headers read (an archived track's from the
    /// bucket), its markers and its mix.
    fn play_open(&self, plan: Plan) -> Result<Session, String> {
        let mut tracks = Vec::new();
        let mut missing = plan.missing;
        for t in plan.tracks {
            let mut parts = Vec::new();
            for p in &t.parts {
                self.go_on()?;
                let bytes = if p.archived {
                    Bytes::Archived(self.archived_track(&plan.id, &p.file)?)
                } else {
                    Bytes::File(plan.dir.join(&p.file))
                };
                parts.push(source::part(bytes).map_err(|e| format!("{}: {e}", p.file))?);
            }
            let source = match Source::new(parts) {
                Ok(s) if s.frames > 0 => s,
                // (A track of no sound, or of parts that don't agree: left out, as one
                // whose file isn't there.)
                _ => {
                    missing.push(t.name);
                    continue;
                }
            };
            // (Its waveform data beside its first file: `01 Vox.peaks`. Kept in the folder
            // when the recording is archived.)
            let peaks = plan.dir.join(Path::new(&t.file).with_extension("peaks"));
            let peaks = peaks.is_file().then_some(peaks);
            tracks.push(Track {
                k: t.k,
                name: t.name,
                channels: usize::from(source.channels).min(2),
                source,
                peaks,
            });
        }
        let duration_ms = tracks
            .iter()
            .map(|t| {
                (u128::from(t.source.frames) * 1000).div_ceil(u128::from(t.source.rate)) as u64
            })
            .max()
            .unwrap_or(0);
        if duration_ms == 0 {
            return Err("a recording with nothing recorded".into());
        }
        let rate = if plan.rate > 0 {
            plan.rate
        } else {
            tracks.first().map_or(OUT_RATE, |t| t.source.rate)
        };
        // A mixdown made to the recording's end (half a second's leeway: its length is
        // the longest track's).
        let whole = duration_ms as f64 / 1000.0 - 0.5;
        let mix = plan
            .mixdown
            .and_then(|(path, file, to_s)| {
                let s = Source::new(vec![source::part(Bytes::File(file)).ok()?]).ok()?;
                (to_s >= whole && s.frames as f64 / f64::from(s.rate) >= whole)
                    .then_some(Mix::Mixdown { path, source: s })
            })
            .unwrap_or(Mix::Sum);
        Ok(Session {
            id: plan.id,
            ver: plan.ver,
            name: plan.name,
            rate,
            duration_ms,
            set: plan.set,
            tracks,
            missing,
            mix,
            markers: markers_of(&plan.dir, rate),
        })
    }
}
