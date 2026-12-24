//! Recordings of a time range, or named by their ids, as one file (§V.7): their sound decoded and mixed on one
//! 48 kHz mono timeline, as it happened (`real`: the gaps kept) or close together
//! (`packed`: each gap shortened, talks over each other kept so), each talk brought toward
//! the site's loudness target from its own loudness, a limiter under the ceiling, and a
//! chapter for each talk. A 16-bit WAV (a `cue ` and `LIST`/`adtl` chunk of labels) or Ogg
//! Opus (chapter comments in its `OpusTags`).
//!
//! Made on a thread that may wait, into a file in Voice's folder written as it is mixed:
//! a long range is never held whole. The desk's export finishes its files with the same
//! gain and limiter ([`idn_dsp::finish`]).

use crate::analyse::{Decoded, RATE};
use crate::hub::Hub;
use crate::store::Transmission;
use idn_common::pcm::Pcm;
use idn_common::wav::{WavCue, WavWriter, cue_chunks};
use idn_dsp::finish::{Chapter, Limiter, chapter_comments, gain_to, lin};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Samples a ms.
const PER_MS: u64 = RATE as u64 / 1000;
/// Samples mixed at a time.
const BLOCK: usize = 4800;
/// An Opus packet of the export: 20 ms.
const OPUS_FRAME: usize = 960;
/// The export's Opus bit rate: speech, mono.
const OPUS_BITRATE: u32 = 32_000;

/// The file made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// 16-bit PCM WAV.
    Wav,
    /// Ogg Opus.
    Opus,
}

impl Format {
    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "wav" => Some(Format::Wav),
            "opus" => Some(Format::Opus),
            _ => None,
        }
    }

    /// Its file name's extension.
    pub fn extension(self) -> &'static str {
        match self {
            Format::Wav => "wav",
            Format::Opus => "opus",
        }
    }

    /// Its content type.
    pub fn content_type(self) -> &'static str {
        match self {
            Format::Wav => "audio/wav",
            Format::Opus => crate::clips::CONTENT_TYPE,
        }
    }
}

/// How the talks are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// As they happened: the time between them kept.
    Real,
    /// Each gap longer than `packed_gap_ms` shortened to it; talks over each other stay so.
    Packed,
}

/// How each talk's level is set, and the ceiling over the mix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Levels {
    /// Each talk brought toward `target_db` from its loudness (a talk with none as it is).
    pub level_match: bool,
    /// LUFS.
    pub target_db: f32,
    /// A talk's gain at most either way, dB.
    pub range_db: f32,
    /// The highest sample, dBFS.
    pub ceiling_db: f32,
}

/// A talk placed on the export's timeline.
#[derive(Debug, Clone)]
pub struct Placed {
    pub t: Transmission,
    /// Its first sample in the file.
    pub at: u64,
    pub gain: f32,
    /// Its chapter's name: who talked and where.
    pub name: String,
}

/// The talks of an export, placed.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub clips: Vec<Placed>,
    /// The file's length in samples as the entries say (the sound decoded may differ by a
    /// packet).
    pub samples: u64,
}

impl Plan {
    /// Its chapters: one for each talk, where it starts.
    pub fn chapters(&self) -> Vec<Chapter> {
        self.clips
            .iter()
            .map(|p| Chapter {
                at_s: p.at as f64 / f64::from(RATE),
                name: p.name.clone(),
            })
            .collect()
    }
}

/// Lays `clips` out on one timeline from the first one's start, as `mode` says (gaps
/// shortened to `packed_gap_ms` when packed), each with its gain and its chapter's name
/// (`name`). With `one_copy`, a talk recorded in several channels at once (one talker, one
/// start) is taken once.
pub fn plan(
    mut clips: Vec<Transmission>,
    mode: Mode,
    packed_gap_ms: u64,
    levels: &Levels,
    one_copy: bool,
    name: impl Fn(&Transmission) -> String,
) -> Plan {
    clips.sort_by_key(|t| (t.start_ms, t.id));
    if one_copy {
        let mut seen = HashSet::new();
        clips.retain(|t| seen.insert((t.from_key().to_owned(), t.start_ms)));
    }
    let Some(origin) = clips.first().map(|t| t.start_ms) else {
        return Plan::default();
    };
    let gap_most = packed_gap_ms.min(i64::MAX as u64) as i64;
    let (mut shift, mut ended, mut samples) = (0i64, origin, 0u64);
    let mut out = Vec::with_capacity(clips.len());
    for t in clips {
        if mode == Mode::Packed {
            let gap = t.start_ms - ended;
            if gap > gap_most {
                shift += gap - gap_most;
            }
        }
        ended = ended.max(t.end_ms);
        let at_ms = (t.start_ms - origin - shift).max(0) as u64;
        let len_ms = (t.end_ms - t.start_ms).max(0) as u64;
        samples = samples.max((at_ms + len_ms) * PER_MS);
        let gain = match (levels.level_match, t.loudness_db) {
            (true, Some(l)) => gain_to(l, levels.target_db, levels.range_db).map_or(1.0, lin),
            _ => 1.0,
        };
        out.push(Placed {
            name: name(&t),
            at: at_ms * PER_MS,
            gain,
            t,
        });
    }
    Plan {
        clips: out,
        samples,
    }
}

/// When the first talk of `clips` starts and the last one ends (ms since 1970); none
/// without any.
pub fn ends(clips: &[Transmission]) -> Option<(i64, i64)> {
    let from = clips.iter().map(|t| t.start_ms).min()?;
    let until = clips.iter().map(|t| t.end_ms).max()?;
    Some((from, until))
}

/// What [`write`] made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Done {
    /// The file's sound, samples.
    pub samples: u64,
    /// Talks in it, and those whose sound couldn't be read (silence in their place).
    pub clips: usize,
    pub missing: usize,
}

/// Where the mix goes.
enum Sink {
    Wav(WavWriter<BufWriter<File>>),
    Opus {
        enc: idn_voice_audio::Encoder,
        ogg: crate::ogg::Writer,
        file: BufWriter<File>,
        /// Samples not yet coded (less than a packet).
        fifo: Vec<f32>,
    },
}

impl Sink {
    fn open(path: &Path, format: Format, plan: &Plan) -> io::Result<Sink> {
        match format {
            Format::Wav => Ok(Sink::Wav(WavWriter::create(path, Pcm::I16, 1, RATE)?)),
            Format::Opus => {
                let mut cfg = idn_voice_audio::EncoderConfig::handset(RATE, 0);
                cfg.bitrate = OPUS_BITRATE;
                let enc = idn_voice_audio::Encoder::new(cfg)?;
                let seconds = plan.samples as f64 / f64::from(RATE) + 1.0;
                let comments = chapter_comments(&plan.chapters(), seconds);
                let serial = (crate::hub::now_ms() as u64 & 0xffff_ffff) as u32;
                let (ogg, head) =
                    crate::ogg::Writer::with_tags(serial, 1, crate::ogg::VENDOR, &comments);
                let mut file = BufWriter::with_capacity(1 << 16, File::create(path)?);
                file.write_all(&head)?;
                Ok(Sink::Opus {
                    enc,
                    ogg,
                    file,
                    fifo: Vec::with_capacity(OPUS_FRAME + BLOCK),
                })
            }
        }
    }

    fn write(&mut self, samples: &[f32]) -> io::Result<()> {
        match self {
            Sink::Wav(w) => w.write(samples),
            Sink::Opus {
                enc,
                ogg,
                file,
                fifo,
            } => {
                fifo.extend_from_slice(samples);
                let mut at = 0;
                while fifo.len() - at >= OPUS_FRAME {
                    let p = enc.encode(&fifo[at..at + OPUS_FRAME])?;
                    if let Some(page) = ogg.push(p) {
                        file.write_all(&page)?;
                    }
                    at += OPUS_FRAME;
                }
                fifo.drain(..at);
                Ok(())
            }
        }
    }

    /// The file ended: a WAV's cues for `chapters` (those inside its `samples`); an Opus
    /// stream's last packet, padded with silence past the decoder's pre-skip.
    fn finish(self, chapters: &[Chapter], samples: u64) -> io::Result<()> {
        match self {
            Sink::Wav(mut w) => {
                let cues: Vec<WavCue> = chapters
                    .iter()
                    .map(|c| ((c.at_s * f64::from(RATE)).round() as u64, &c.name))
                    .filter(|(at, _)| *at < samples && *at <= u64::from(u32::MAX))
                    .enumerate()
                    .map(|(i, (at, name))| WavCue {
                        id: i as u32 + 1,
                        at: at as u32,
                        label: name.clone(),
                    })
                    .collect();
                w.end_with(&cue_chunks(&cues))?;
                w.get_mut().get_ref().sync_data()
            }
            Sink::Opus {
                mut enc,
                mut ogg,
                mut file,
                mut fifo,
            } => {
                // (The decoder drops the pre-skip from the start: as much silence at the
                // end keeps the last sound, then up to a whole packet.)
                fifo.resize(fifo.len() + usize::from(crate::ogg::PRE_SKIP), 0.0);
                let whole = fifo.len().div_ceil(OPUS_FRAME) * OPUS_FRAME;
                fifo.resize(whole, 0.0);
                for f in fifo.chunks(OPUS_FRAME) {
                    let p = enc.encode(f)?;
                    if let Some(page) = ogg.push(p) {
                        file.write_all(&page)?;
                    }
                }
                file.write_all(&ogg.finish())?;
                file.flush()?;
                file.get_ref().sync_data()
            }
        }
    }
}

/// The talks `plan` places, decoded, mixed and limited into a new file at `path` as
/// `format` (at most `most` samples). A talk whose sound can't be read is silence (and
/// counted). Once `stop` is set it ends with an `Interrupted` error, the file unfinished.
/// On a thread that may wait.
pub fn write(
    hub: &Hub,
    plan: &Plan,
    format: Format,
    levels: &Levels,
    most: u64,
    path: &Path,
    stop: &AtomicBool,
) -> io::Result<Done> {
    let going = || {
        if stop.load(Ordering::Relaxed) {
            let why = "the export was stopped";
            return Err(io::Error::new(io::ErrorKind::Interrupted, why));
        }
        Ok(())
    };
    let mut sink = Sink::open(path, format, plan)?;
    let mut limiter = Limiter::new(levels.ceiling_db, RATE, 1);
    let (mut mix, mut tmp) = (vec![0f32; BLOCK], vec![0f32; BLOCK]);
    let mut limited: Vec<f32> = Vec::with_capacity(BLOCK + 512);
    let mut active: Vec<(usize, Decoded)> = Vec::new();
    let (mut next, mut pos, mut missing) = (0usize, 0u64, 0usize);
    let clips = &plan.clips;
    while (next < clips.len() || !active.is_empty()) && pos < most {
        going()?;
        let end = pos + BLOCK as u64;
        while next < clips.len() && clips[next].at < end {
            // (Opening one may wait for the bucket.)
            going()?;
            match Decoded::open(hub, &clips[next].t) {
                Ok(d) => active.push((next, d)),
                Err(e) => {
                    missing += 1;
                    crate::log_as(
                        hub.log_name.as_deref(),
                        &format!(
                            "voice: export: recording {} left out: {e}",
                            clips[next].t.id
                        ),
                    );
                }
            }
            next += 1;
        }
        mix.fill(0.0);
        // How far into this block sound reaches.
        let mut reach = 0usize;
        active.retain_mut(|(i, d)| {
            let p = &clips[*i];
            let from = p.at.saturating_sub(pos) as usize;
            let want = BLOCK - from;
            let n = d.fill(&mut tmp[..want]).unwrap_or(0);
            for (m, x) in mix[from..from + n].iter_mut().zip(&tmp[..n]) {
                *m += x * p.gain;
            }
            reach = reach.max(from + n);
            n == want
        });
        // The last block ends where the sound does; a block between talks is silence.
        let len = if next >= clips.len() && active.is_empty() {
            reach
        } else {
            BLOCK
        };
        let len = len.min((most - pos) as usize);
        for &x in &mix[..len] {
            limiter.frame(&[x], &mut limited);
        }
        sink.write(&limited)?;
        limited.clear();
        pos += len as u64;
    }
    limiter.flush(&mut limited);
    sink.write(&limited)?;
    sink.finish(&plan.chapters(), pos)?;
    Ok(Done {
        samples: pos,
        clips: clips.len(),
        missing,
    })
}

/// `YYYYMMDD-HHMMSS` (UTC) of `ms` since 1970, for an export's file name.
pub fn stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (y, m, d) = idn_common::epoch::civil_from_days(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// An export's file name: `voice-FROM-to-UNTIL.wav` (or `.opus`), the range's ends (of
/// recordings named by their ids, [`ends`]).
pub fn file_name(since_ms: i64, until_ms: i64, format: Format) -> String {
    format!(
        "voice-{}-to-{}.{}",
        stamp(since_ms),
        stamp(until_ms),
        format.extension()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn talk(id: u64, from: &str, start_ms: i64, end_ms: i64) -> Transmission {
        Transmission {
            id,
            channel: Some(1),
            from: from.into(),
            start_ms,
            end_ms,
            frames: ((end_ms - start_ms) / 20) as u32,
            ..Default::default()
        }
    }

    const LEVELS: Levels = Levels {
        level_match: true,
        target_db: -20.0,
        range_db: 12.0,
        ceiling_db: -1.0,
    };

    /// Real: each talk where it happened from the first; packed: gaps over the most
    /// shortened to it, talks over each other kept so.
    #[test]
    fn talks_are_placed() {
        let clips = vec![
            talk(2, "bob", 10_000, 11_000),
            talk(1, "ann", 1_000, 2_000),
            talk(3, "cy", 10_500, 12_000),
        ];
        let real = plan(clips.clone(), Mode::Real, 250, &LEVELS, true, |t| {
            t.from.clone()
        });
        let at: Vec<u64> = real.clips.iter().map(|p| p.at / PER_MS).collect();
        assert_eq!(at, [0, 9_000, 9_500]);
        assert_eq!(real.samples, 11_000 * PER_MS);
        let packed = plan(clips, Mode::Packed, 250, &LEVELS, true, |t| t.from.clone());
        let at: Vec<u64> = packed.clips.iter().map(|p| p.at / PER_MS).collect();
        // ann 0–1000, a 250 ms gap, bob 1250–2250, cy over bob from 1750.
        assert_eq!(at, [0, 1_250, 1_750]);
        assert_eq!(packed.samples, 3_250 * PER_MS);
        assert_eq!(packed.chapters()[1].name, "bob");
    }

    /// A talk recorded in two channels at once is taken once when asked.
    #[test]
    fn one_copy_of_a_talk() {
        let mut b = talk(2, "ann", 1_000, 2_000);
        b.channel = Some(2);
        let clips = vec![talk(1, "ann", 1_000, 2_000), b];
        assert_eq!(
            plan(clips.clone(), Mode::Real, 250, &LEVELS, true, |_| {
                String::new()
            })
            .clips
            .len(),
            1
        );
        assert_eq!(
            plan(clips, Mode::Real, 250, &LEVELS, false, |_| String::new())
                .clips
                .len(),
            2
        );
    }

    /// Each talk's gain toward the target, held to the range; none without a loudness.
    #[test]
    fn talks_are_levelled() {
        let mut quiet = talk(1, "a", 0, 1000);
        quiet.loudness_db = Some(-40.0);
        let mut loud = talk(2, "b", 2000, 3000);
        loud.loudness_db = Some(-14.0);
        let unknown = talk(3, "c", 4000, 5000);
        let p = plan(
            vec![quiet, loud, unknown],
            Mode::Real,
            250,
            &LEVELS,
            false,
            |_| String::new(),
        );
        assert!((p.clips[0].gain - lin(12.0)).abs() < 1e-4);
        assert!((p.clips[1].gain - lin(-6.0)).abs() < 1e-4);
        assert_eq!(p.clips[2].gain, 1.0);
        let off = Levels {
            level_match: false,
            ..LEVELS
        };
        let mut quiet = talk(1, "a", 0, 1000);
        quiet.loudness_db = Some(-40.0);
        assert_eq!(
            plan(vec![quiet], Mode::Real, 250, &off, false, |_| String::new()).clips[0].gain,
            1.0
        );
    }

    /// From the first start to the last end, whatever the order.
    #[test]
    fn the_ends_of_some_talks() {
        let clips = [
            talk(3, "cy", 5_000, 6_000),
            talk(1, "ann", 1_000, 9_000),
            talk(2, "bob", 2_000, 3_000),
        ];
        assert_eq!(ends(&clips), Some((1_000, 9_000)));
        assert_eq!(ends(&[]), None);
    }

    #[test]
    fn file_names_give_the_range() {
        // 2026-12-20 14:03:09 UTC.
        let ms = 1_797_775_389_000;
        assert_eq!(stamp(ms), "20261220-140309");
        assert_eq!(
            file_name(ms, ms + 3_600_000, Format::Opus),
            "voice-20261220-140309-to-20261220-150309.opus"
        );
    }
}
