//! A file player's commands: looping, restarting.

use super::*;

impl Play {
    /// The file read to its end: what the decoders still hold is queued (pictures wait in
    /// there for those shown before them, and for the frame threads). Without it a file's
    /// last pictures were never shown. The decoders are left ready for a new start.
    pub(super) fn drain_decoders(&mut self) {
        // To the download helpers like any others when on the GPU (downloading them here
        // held playback up for about a second at every seam of a loop), queued with the
        // lateness rule.
        if let Some(tb) = self.vstream.as_ref().map(|s| s.time_base)
            && let Some(mut d) = self.vdec.take()
        {
            d.drain();
            loop {
                steps::step();
                let (frame, ts, gpu) = match d.receive_owned() {
                    Ok(Some(x)) => x,
                    Ok(None) => break,
                    Err(e) => {
                        // Said: a picture lost at the end shows here.
                        idn_open_protocol::log::log(&format!(
                            "player: at the end of the file: {e}"
                        ));
                        break;
                    }
                };
                let Some(ts) = ts else { continue };
                let t = Self::us(tb, ts) + self.loop_offset;
                if t < self.skip_until {
                    continue; // (from before a seek's place)
                }
                // Counted like any picture's time: a one-picture file (a still) has only
                // this one, and its loop's length comes from it.
                self.last_video_t = self.last_video_t.max(t);
                // (Here as for any other: one that stays on the GPU goes out by another way,
                // where nothing looks.)
                self.late_by(t);
                self.take_picture(frame, gpu, t);
            }
            d.flush();
            // (Unless its last pictures moved the file to a software decoder.)
            self.vdec.get_or_insert(d);
        }
        // The sound too: without it the last AAC frame or two (about 21 ms) went missing, and
        // at a loop's seam receivers keeping the sound to a sample count heard it a frame
        // off after it.
        if let Some(d) = self.adec.as_mut() {
            d.drain();
            self.audio_out();
            if let Some(d) = self.adec.as_mut() {
                d.flush();
            }
        }
    }

    /// At the end of a looped file (its decoders drained): the file is read again from the
    /// start, and its times continue after this pass's end, so the media keeps flowing
    /// through the seam. `false` if the file can't be looped (no
    /// duration and nothing played).
    pub(super) fn loop_around(&mut self) -> io::Result<bool> {
        // A still (a 4K picture file was opened and decoded again every
        // pass, about 10 a second, and fell behind): its picture again, a period on.
        if let Some(f) = self.still.clone() {
            let period = self.vstream.as_ref().map_or(40_000, |s| {
                1_000_000 * s.frame_rate.1.max(1) as i64 / s.frame_rate.0.max(1) as i64
            });
            let t = self.last_video_t + period.max(1);
            self.last_video_t = t;
            self.loop_offset = t;
            self.due.put((t, 0), Item::Video(f));
            return Ok(true);
        }
        // The pass's end, from the file's duration or else its last picture (a
        // still's one picture only came out as the decoder was drained).
        let duration = self
            .demux
            .duration_us
            .filter(|d| *d > 0)
            .map(|d| self.loop_offset + d)
            .or_else(|| {
                let period = self.vstream.as_ref().map(|s| {
                    1_000_000 * s.frame_rate.1.max(1) as i64 / s.frame_rate.0.max(1) as i64
                });
                period.map(|p| end_after(self.last_video_t, p, self.demux.start_us))
            })
            .filter(|end| *end > self.loop_offset);
        let Some(end) = duration else {
            return Ok(false);
        };
        // One picture this pass and no sound: a still, kept from here on. Only of a whole
        // pass: after a seek to its last picture a video gives one too (it was taken for a
        // still, and stood on that picture for good).
        if self.from_start && self.pass_pictures == 1 && self.astream.is_none() {
            self.still = self.last_picture.take();
        }
        self.pass_pictures = 0;
        self.from_start = true;
        if self.still.is_some() {
            return Ok(true);
        }
        self.demux.rewind()?;
        self.due.state.lock_ok().start_us = self.demux.start_us;
        self.away_waits.reset();
        self.park_retiring();
        self.coded.clear();
        self.coded_audio.clear();
        self.loop_offset = end;
        self.skip_until = end;
        self.at_end = false;
        Ok(true)
    }

    /// Starts again at file position `at` (µs from the file's start, 0 to its duration):
    /// a loop or a seek.
    pub(super) fn restart(&mut self, at: i64) -> io::Result<()> {
        let pos = at;
        // Media time is the file's own timestamps (a file whose first one is past 0, an
        // MPEG-TS at 1.4 s, say, starts there), as `media::seek_before` counts.
        let at = media_time_at(pos, self.demux.start_us);
        if pos <= 0 {
            self.demux.rewind()?;
        } else if let Err(e) = self.demux.seek(at) {
            // A file that can't seek there (a raw H.264 stream has no index): nothing
            // has changed yet, so it plays on where it was (it used to end the player).
            idn_open_protocol::log::log(&format!(
                "player: can't seek this file to {:.1} s ({e}); playing on",
                pos as f64 / 1e6
            ));
            return Ok(());
        }
        // Read from here: a pass of its own, counted anew.
        self.pass_pictures = 0;
        self.last_picture = None;
        self.still = None;
        self.from_start = pos <= 0;
        for d in [&mut self.vdec, &mut self.adec].into_iter().flatten() {
            d.flush();
        }
        if let Some(dl) = self.downloads.as_mut() {
            dl.clear();
        }
        // Nothing goes out until the new place is ready.
        // Pre-roll: decode a few pictures before the clock starts again, or the first
        // ones after the seam come out late (decoder delay) and the loop shows a gap of
        // a few hundred ms.
        // (What waited is freed with the lock let go.)
        let _old = {
            let mut g = self.due.state.lock_ok();
            (g.held, g.started, g.downloading) = (true, false, None);
            g.start_us = self.demux.start_us;
            // Timecodes keep going up.
            g.tc0 = g.last_tc + 400_000 - at * 10;
            std::mem::take(&mut g.queue)
        };
        self.coded.clear();
        self.coded_audio.clear();
        self.at_end = false;
        self.park_retiring();
        self.loop_offset = 0;
        self.last_video_t = at;
        self.last_audio_t = at;
        self.skip_until = at;
        let mut reads = 0;
        let pictures = |p: &Self| {
            p.due
                .state
                .lock_ok()
                .queue
                .keys()
                .filter(|k| k.1 == 0)
                .count()
                + p.downloads.as_ref().map_or(0, |d| d.len())
        };
        while !self.at_end && reads < 64 && pictures(self) < 8 && self.pictures_fit() {
            self.read_one()?;
            reads += 1;
        }
        // The pre-rolled pictures in the queue before the clock starts.
        let end = Instant::now() + Duration::from_secs(1);
        while self.downloads.as_ref().is_some_and(|d| !d.is_empty()) && Instant::now() < end {
            self.collect_downloads(Some(Duration::from_millis(20)));
        }
        let mut g = self.due.state.lock_ok();
        let first = g.queue.keys().next().map_or(at, |k| k.0);
        g.start_at(first);
        g.held = false;
        self.due.changed.notify_all();
        Ok(())
    }

    /// The file couldn't be read: a looped one is opened again after a wait and starts at
    /// `at`, what was read before still playing meanwhile and the last picture staying on
    /// (a background on a network share stopped for good at one short outage). Any other
    /// ends with the error.
    pub(super) fn lost(&mut self, e: io::Error, at: i64) -> io::Result<()> {
        if self.ctl.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if !self.comes_back {
            return Err(e);
        }
        // A start that failed on the way: the little it read isn't played.
        let started = self.due.state.lock_ok().started;
        if !started {
            if let Some(dl) = self.downloads.as_mut() {
                dl.clear();
            }
            let _old = {
                let mut g = self.due.state.lock_ok();
                (g.held, g.downloading) = (false, None);
                std::mem::take(&mut g.queue)
            };
        }
        if self.away.is_none() {
            idn_open_protocol::log::log(&format!(
                "player: {e}; the looped file is opened again until it can be read"
            ));
        }
        self.away = Some(Away {
            again: Instant::now() + self.away_waits.next(),
            at,
        });
        self.ctl.status.lock_ok().state = PlayerState::Failed(format!("{e}; opening it again"));
        Ok(())
    }

    /// Opens a file that couldn't be read again, once its wait is over ([`Play::lost`]).
    pub(super) fn open_again(&mut self) -> io::Result<()> {
        let Some(Away { at, .. }) = self.away.filter(|a| Instant::now() >= a.again) else {
            return Ok(());
        };
        self.pass_pictures = 0;
        // (`restart` opens it again itself for its start.)
        let opened = match at {
            0 => Ok(()),
            _ => self.demux.rewind(),
        };
        if let Err(e) = opened.and_then(|()| self.restart(at)) {
            return self.lost(e, at);
        }
        self.away = None;
        idn_open_protocol::log::log("player: the file can be read again: playing on");
        // Paused: show where it now is.
        self.show_here();
        self.ctl.status.lock_ok().state = if self.paused {
            PlayerState::Paused
        } else {
            PlayerState::Playing
        };
        Ok(())
    }

    /// Paused, the picture at the new place is shown.
    fn show_here(&self) {
        self.due.state.lock_ok().show = self.paused;
        self.due.changed.notify_all();
    }

    pub(super) fn commands(&mut self) -> io::Result<()> {
        loop {
            let Some(c) = self.ctl.cmds.lock_ok().pop_front() else {
                return Ok(());
            };
            match c {
                Cmd::Pause if !self.paused => {
                    self.paused = true;
                    // Where it stopped, to carry on from there.
                    let mut g = self.due.state.lock_ok();
                    g.media0 = g.now_media();
                    g.paused = true;
                    self.ctl.status.lock_ok().state = PlayerState::Paused;
                }
                Cmd::Resume if self.paused => {
                    self.paused = false;
                    let mut g = self.due.state.lock_ok();
                    g.wall0 = g.clock.elapsed();
                    g.paused = false;
                    self.due.changed.notify_all();
                }
                // A later seek already waiting: this one is skipped (a slider dragged sends
                // dozens, and each pre-rolls the decoder: the player lagged behind it).
                Cmd::Seek(_)
                    if self
                        .ctl
                        .cmds
                        .lock_ok()
                        .iter()
                        .any(|c| matches!(c, Cmd::Seek(_))) => {}
                // Not there now: it starts there once it is.
                Cmd::Seek(to) if self.away.is_some() => {
                    if let Some(a) = self.away.as_mut() {
                        a.at = to.as_micros() as i64;
                    }
                }
                Cmd::Seek(to) => {
                    let at = to.as_micros() as i64;
                    match self.restart(at) {
                        // Paused: show where it now is, not stay on the old picture.
                        Ok(()) => self.show_here(),
                        // A looped file gone: it starts there once it can be read (it
                        // started from 0).
                        Err(e) => self.lost(e, at)?,
                    }
                }
                _ => {}
            }
        }
    }
}

/// The media time (µs, the file's own timestamps) of file position `pos` (µs from the
/// file's first timestamp, `start_us`).
pub(super) fn media_time_at(pos: i64, start_us: i64) -> i64 {
    pos.max(0) + start_us
}

/// The media time a pass's sound ends at: the file's own timestamps run from `start_us`
/// for `duration_us`, a pass on from `loop_offset` (without `start_us`, the last
/// `start_us` of every pass's sound was dropped).
pub(super) fn pass_end(loop_offset: i64, start_us: i64, duration_us: Option<i64>) -> Option<i64> {
    duration_us
        .filter(|d| *d > 0)
        .map(|d| loop_offset + start_us + d)
}

/// The end of a pass whose file says no duration, as the next pass's times are added to it:
/// a picture's `period` after the last picture's time `last_t`, less the file's first
/// timestamp `start_us`, which every pass's times hold already.
pub(super) fn end_after(last_t: i64, period: i64, start_us: i64) -> i64 {
    last_t + period - start_us
}

/// The file position (µs from its first timestamp, `start_us`) of media time `t`: a
/// looped file's media time keeps growing across passes, its position goes round
/// within `duration_us`.
pub(super) fn file_position(t: i64, start_us: i64, duration_us: Option<u64>, looped: bool) -> u64 {
    let pos = t.saturating_sub(start_us).max(0) as u64;
    match duration_us.filter(|&d| d > 0) {
        Some(d) if looped => pos % d,
        _ => pos,
    }
}

#[cfg(test)]
mod tests {
    use super::{end_after, file_position, media_time_at, pass_end};

    #[test]
    fn a_pass_without_a_duration_is_followed_without_a_gap() {
        // 25 pictures of 40 ms from 1.4 s on: the last at 2.36 s.
        let (start, period) = (1_400_000, 40_000);
        let last = start + 24 * period;
        let end = end_after(last, period, start);
        assert_eq!(end, 1_000_000);
        // The next pass's first picture comes a period after the last.
        assert_eq!(start + end, last + period);
        assert_eq!(end_after(end + last, period, start), 2 * end);
    }

    #[test]
    fn pass_sound_ends_at_the_files_start_plus_its_duration() {
        // A file whose timestamps start at 1.4 s, 10 s long: its sound runs to 11.4 s.
        let (start, d) = (1_400_000, Some(10_000_000));
        assert_eq!(pass_end(0, start, d), Some(11_400_000));
        // The second pass (loop_offset = the first's end, as loop_around sets it).
        assert_eq!(pass_end(10_000_000, start, d), Some(21_400_000));
        // A file starting at 0, and one without a duration.
        assert_eq!(pass_end(0, 0, d), Some(10_000_000));
        assert_eq!(pass_end(0, start, None), None);
        assert_eq!(pass_end(0, start, Some(0)), None);
    }

    #[test]
    fn positions_count_from_the_files_start() {
        // A file whose timestamps start at 1.4 s, 10 s long.
        let (start, d) = (1_400_000, Some(10_000_000));
        assert_eq!(media_time_at(0, start), start);
        assert_eq!(media_time_at(2_000_000, start), 3_400_000);
        assert_eq!(media_time_at(-5, start), start);
        assert_eq!(file_position(start, start, d, false), 0);
        assert_eq!(file_position(3_400_000, start, d, false), 2_000_000);
        // Before its start (a priming frame): 0.
        assert_eq!(file_position(1_000_000, start, d, false), 0);
        // Looped: the second pass's times are a duration on.
        assert_eq!(
            file_position(3_400_000 + 10_000_000, start, d, true),
            2_000_000
        );
        // A seek and back: the same position.
        let t = media_time_at(7_250_000, start);
        assert_eq!(file_position(t, start, d, true), 7_250_000);
        // No duration: no wrapping.
        assert_eq!(
            file_position(start + 25_000_000, start, None, true),
            25_000_000
        );
    }
}
