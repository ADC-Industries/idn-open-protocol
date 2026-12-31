//! The sound of a file for a transcript: any file FFmpeg opens, one of its sound streams,
//! decoded a second at a time as it is asked for: mono, at the rate asked, on the file's
//! own time.

use super::*;
use idn_common::code::Code;
use idn_common::media_worker::{Listen, NO_SOUND, UNREADABLE};
use idn_common::text::without_paths;
use std::sync::Arc;

/// The rates a file's sound is given at.
const RATES: std::ops::RangeInclusive<u32> = 8_000..=192_000;

/// A file's sound being read ([`Listen`]).
pub(super) struct Hearing {
    reader: AudioReader,
    /// The file's own channels, all of them read.
    channels: usize,
    /// Samples still wanted (`None`: to the sound's end).
    left: Option<u64>,
    /// The file, for what is said when it can't be read further.
    path: std::path::PathBuf,
    /// How long it is, ms, as far as the file says.
    pub(super) length_ms: Option<u64>,
    buf: Vec<f32>,
}

impl Hearing {
    /// Opens the sound `what` asks for; an error has its code ([`Code`]).
    pub(super) fn open(what: &Listen, stop: Arc<AtomicBool>) -> io::Result<Hearing> {
        if !RATES.contains(&what.rate) {
            return Err(Code::BadRequest.io("rate: 8000 to 192000 samples a second"));
        }
        if what.to_ms.is_some_and(|to| to <= what.from_ms) {
            return Err(Code::BadRequest.io("to_ms: later than from_ms"));
        }
        // (A file that isn't there is no fault of what it is.)
        std::fs::File::open(&what.path).map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::NotFound => Code::NotFound,
                _ => Code::Failed,
            };
            code.io(format!("the file can't be opened: {e}"))
        })?;
        let unread = |e: io::Error| unreadable(&what.path, &e);
        let d = Demuxer::open_local(&what.path.to_string_lossy(), stop).map_err(unread)?;
        let sounds: Vec<u32> = d
            .streams
            .iter()
            .filter(|s| !s.video && s.channels > 0)
            .map(|s| s.channels)
            .collect();
        if sounds.is_empty() {
            return Err(Code::Unsupported.io(NO_SOUND));
        }
        let Some(&channels) = sounds.get(what.stream) else {
            return Err(Code::BadRequest.io(format!(
                "stream: the file has {} of sound, numbered from 0",
                sounds.len()
            )));
        };
        let file_ms = d
            .duration_us
            .and_then(|us| u64::try_from(us / 1000).ok())
            .filter(|ms| *ms > 0);
        let end_ms = match (what.to_ms, file_ms) {
            (Some(to), Some(end)) => Some(to.min(end)),
            (to, end) => to.or(end),
        };
        let channels = channels.min(64) as u16;
        let cfg = AudioReaderConfig {
            sample_rate: what.rate,
            channels,
            in_point: Duration::from_millis(what.from_ms),
            ..Default::default()
        };
        let reader = AudioReader::of_stream(d, what.stream, cfg).map_err(unread)?;
        Ok(Hearing {
            reader: reader.until_its_end(),
            channels: usize::from(channels),
            left: what.to_ms.map(|to| samples(to - what.from_ms, what.rate)),
            path: what.path.clone(),
            length_ms: end_ms.map(|end| end.saturating_sub(what.from_ms)),
            buf: Vec::new(),
        })
    }

    /// The next samples into `out`: how many, fewer than asked only at the end.
    pub(super) fn read(&mut self, out: &mut [f32]) -> io::Result<usize> {
        let most = self.left.map_or(out.len(), |l| {
            out.len().min(usize::try_from(l).unwrap_or(usize::MAX))
        });
        if most == 0 {
            return Ok(0);
        }
        self.buf.resize(most * self.channels, 0.0);
        let pos = self.reader.position();
        let n = self
            .reader
            .read(pos, &mut self.buf)
            .map_err(|e| unreadable(&self.path, &e))?;
        mono(&self.buf[..n * self.channels], self.channels, out);
        if let Some(l) = &mut self.left {
            *l -= n as u64;
        }
        Ok(n)
    }
}

/// The refusal of the file at `path`, which failed to decode with `e`: FFmpeg's words with
/// the file's name in place of its path.
fn unreadable(path: &std::path::Path, e: &io::Error) -> io::Error {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let why = e.to_string().replace(&*path.to_string_lossy(), &name);
    Code::Unsupported.io(format!("{UNREADABLE}: {}", without_paths(&why)))
}

/// `ms` in samples at `rate`.
fn samples(ms: u64, rate: u32) -> u64 {
    u64::try_from(u128::from(ms) * u128::from(rate) / 1000).unwrap_or(u64::MAX)
}

/// The frames of `s` as one channel in `out`: every channel in it, whatever each is said to
/// be (a layout's own mix leaves its bass channel out, which in a recording of eight
/// microphones is one of them). Divided by the root of their number, not by it: who speaks
/// on one channel of six isn't taken for quiet.
fn mono(s: &[f32], channels: usize, out: &mut [f32]) {
    let part = 1.0 / (channels as f32).sqrt();
    for (o, f) in out.iter_mut().zip(s.chunks_exact(channels)) {
        *o = f.iter().sum::<f32>() * part;
    }
}

#[cfg(test)]
mod tests;
