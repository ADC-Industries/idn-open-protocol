//! One part of a destination's output: one connection, or one file of a recording. Where
//! its time starts, the sound held for its first keyframe, each stream's last time, and
//! what goes on into the next part when a recording is split (the destination's thread
//! keeps only connecting and retrying).

use super::*;

/// How a part writes a packet: (muxer stream, data, pts, length, time base, keyframe).
pub(super) trait Sink {
    fn put(
        &mut self,
        stream: usize,
        data: &[u8],
        pts: i64,
        length: i64,
        tb: (i32, i32),
        key: bool,
    ) -> io::Result<()>;

    /// Before the part's first packets, and again after a pause: it starts on the keyframe
    /// `key`.
    fn start(&mut self, key: &Pkt) -> io::Result<()>;
}

/// What [`Part::take`] did with a packet.
pub(super) enum Took {
    /// Written, held for the start, or left out (from before the part's start, or a sound
    /// track this destination doesn't carry).
    Done,
    /// The part started on this keyframe: its first packets are written.
    Started,
    /// A keyframe passed over for want of the sound packet it falls in: ask the encoder
    /// for another.
    AskKey,
    /// A recording past its split limit: this keyframe is not written here; it starts the
    /// next part ([`Part::next`]).
    Split(Arc<Pkt>),
}

/// When a recording goes on in a new part: every `s` seconds and/or every `mb` megabytes
/// (0: no limit).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SplitAt {
    pub(super) s: u64,
    pub(super) mb: u64,
}

/// One part's state.
pub(super) struct Part {
    /// Sound tracks past the first that this destination carries (a stream: none).
    n_extra: usize,
    /// The sound's sample rate.
    rate: i64,
    /// Where the part's time starts: (video, 90 kHz; sound, samples). `None`: not started
    /// yet, or paused.
    base: Option<(i64, i64)>,
    /// The sound packets before the first keyframe (about 2 s).
    held_audio: VecDeque<Arc<Pkt>>,
    /// Where the first track's packets lie: their times are this and whole AAC frames.
    grid: i64,
    /// Keyframes passed over for want of the sound packet they fall in.
    passed: u32,
    /// Per muxer stream (video, the first sound track, the later ones): the last time
    /// written.
    last: Vec<i64>,
    /// Per muxer stream: the last packet's length, to put the next one right after it.
    dur: Vec<i64>,
    /// A pause: the part's time to carry on from (video, 90 kHz; sound, samples).
    resume: Option<(i64, i64)>,
    /// Something was written.
    wrote: bool,
    /// Bytes written, for the size-based split.
    bytes: u64,
    /// The sound written last (about 2 s): the next part of a split recording holds it, so
    /// it can start with the sound packet its keyframe falls in.
    recent_audio: VecDeque<Arc<Pkt>>,
}

impl Part {
    /// A part not started yet: it starts on the next keyframe.
    pub(super) fn new(n_extra: usize, rate: u32) -> Part {
        let mut dur = vec![AAC_FRAME; 2 + n_extra];
        dur[0] = 3_000;
        Part {
            n_extra,
            rate: rate.max(1) as i64,
            base: None,
            held_audio: VecDeque::new(),
            grid: 0,
            passed: 0,
            last: vec![i64::MIN; 2 + n_extra],
            dur,
            resume: None,
            wrote: false,
            bytes: 0,
            recent_audio: VecDeque::new(),
        }
    }

    /// The next part of a recording split at a keyframe ([`Took::Split`]). It holds the
    /// sound written last, so it starts with the sound packet the keyframe falls in: the
    /// sound from there on, which runs a little ahead of the pictures, is in both parts and
    /// nothing is lost. It starts on that keyframe even when that sound packet is missing:
    /// asking for another keyframe would lose the pictures up to it.
    pub(super) fn next(&mut self) -> Part {
        let mut n = Part::new(self.n_extra, self.rate as u32);
        n.held_audio = std::mem::take(&mut self.recent_audio);
        n.grid = self.grid;
        n.passed = MAX_PASSED;
        n
    }

    /// Something was written into this part.
    pub(super) fn wrote(&self) -> bool {
        self.wrote
    }

    /// Paused: the first time, note where the part's time stops, so that after the pause
    /// the next keyframe starts as at the beginning, its time carrying on (one file, no
    /// gap).
    pub(super) fn pause(&mut self) {
        if self.base.is_some() && self.wrote {
            // A stream nothing was written on yet (a part started on the pictures, its
            // sound not come) carries on from the other's time (from
            // i64::MIN, and the sound after the pause was lost).
            let at = |i: usize| (self.last[i] != i64::MIN).then(|| self.last[i] + self.dur[i]);
            let (mut v, a) = (at(0), at(1));
            // Pictures still to come when it was resumed are lost: the last one stands
            // until the sound's end, or all after it would come that much early.
            if let (Some(shown), Some(end)) = (v, self.sound_end())
                && end - shown > PAUSE_SLACK
            {
                v = Some(end);
            }
            let rate = self.rate;
            self.resume = Some((
                v.or(a.map(|a| a * 90_000 / rate)).unwrap_or(0),
                a.or(v.map(|v| v * rate / 90_000)).unwrap_or(0),
            ));
            self.base = None;
            self.held_audio.clear();
            self.recent_audio.clear();
            self.passed = 0;
        }
    }

    /// The sound's end in the pictures' time (90 kHz), once both have been written.
    fn sound_end(&self) -> Option<i64> {
        self.base?;
        (self.last[0] != i64::MIN && self.last[1] != i64::MIN)
            .then(|| (self.last[1] + self.dur[1]) * 90_000 / self.rate)
    }

    /// The pictures written end a picture or more before the sound does: an encoder gives
    /// them out later than the sound.
    pub(super) fn pictures_behind(&self) -> bool {
        self.sound_end()
            .is_some_and(|end| self.last[0] + 2 * self.dur[0] <= end)
    }

    /// `p` is a picture of a time whose sound is written.
    pub(super) fn owes(&self, p: &Pkt) -> bool {
        let Some((base, _)) = self.base.filter(|_| p.video) else {
            return false;
        };
        self.sound_end().is_some_and(|end| p.pts - base < end)
    }

    fn held_max(&self) -> usize {
        100 * (1 + self.n_extra)
    }

    /// One packet into the part: held, written, or the start of the next part. `file`:
    /// a recording (only recordings split); `expects_sound`: the program has sound, so a
    /// keyframe without its sound packet is passed over (three at most).
    pub(super) fn take(
        &mut self,
        p: Arc<Pkt>,
        file: bool,
        split: SplitAt,
        expects_sound: bool,
        out: &mut impl Sink,
    ) -> io::Result<Took> {
        // A sound track this destination doesn't carry (a stream: the first only).
        if !p.video && p.track > self.n_extra {
            return Ok(Took::Done);
        }
        if !p.video && p.track == 0 {
            self.grid = p.pts.rem_euclid(AAC_FRAME);
        }
        // Auto-split a recording into parts at a keyframe once past the limit: the
        // keyframe starts the next part.
        if let Some((bv, _)) = self.base
            && self.wrote
            && p.video
            && p.key
            && file
        {
            let elapsed_s = ((p.pts - bv) / 90_000).max(0) as u64;
            if (split.s > 0 && elapsed_s >= split.s)
                || (split.mb > 0 && self.bytes >= split.mb.saturating_mul(1_000_000))
            {
                return Ok(Took::Split(p));
            }
        }
        let rate = self.rate;
        let mut started = false;
        if self.base.is_none() {
            if !p.video {
                self.held_audio.push_back(p);
                if self.held_audio.len() > self.held_max() {
                    self.held_audio.pop_front();
                }
                return Ok(Took::Done);
            }
            if !p.key {
                return Ok(Took::Done);
            }
            // The part starts with the sound packet the keyframe falls in, at 0 exactly: a
            // fragmented MP4 can't say that sound starts later than the pictures (the
            // muxer moved its first packet to 0, so players that play sound end to end
            // heard it 0-21 ms early, different every recording); the first picture can
            // start a little late, being shown by its time.
            // Its sound packet is among those held: sound runs ahead of the pictures (the
            // GPU's encoder takes longer), so not the newest (that one came after the
            // keyframe: the file started on the pictures, its first sound moved to 0,
            // 0-21 ms early). None held for it: the next keyframe, asked for (three times
            // at most, sound held or not yet come; a source without sound starts on the
            // pictures).
            let key_in_samples = p.pts * rate / 90_000;
            let at = self.held_audio.iter().rposition(|a| {
                a.track == 0 && a.pts <= key_in_samples && key_in_samples - a.pts < rate / 10
            });
            match at {
                Some(i) => {
                    let a = self.held_audio.remove(i).expect("found above");
                    let (rv, ra) = self.resume.take().unwrap_or((0, 0));
                    self.base = Some((a.pts * 90_000 / rate - rv, a.pts - ra));
                    out.start(&p)?;
                    self.sound(out, 1, &a, ra)?;
                    // The sound after it that came before the keyframe. The later tracks'
                    // packets of its time came before it (they are handed out first):
                    // kept, or those tracks started a frame or two after the first
                    let held: Vec<Arc<Pkt>> = self
                        .held_audio
                        .drain(..)
                        .filter(|q| q.pts >= a.pts)
                        .collect();
                    for q in held {
                        let pts = q.pts - a.pts + ra;
                        let si = 1 + q.track;
                        if pts <= self.last[si] {
                            continue;
                        }
                        self.sound(out, si, &q, pts)?;
                    }
                }
                // No sound yet either (it came after the keyframe): started on the
                // pictures, the first sound packet a few ms in was moved to 0 by the
                // fragmented MP4, a hole of 3-17 ms after it.
                None if self.passed < MAX_PASSED
                    && (!self.held_audio.is_empty() || expects_sound) =>
                {
                    self.passed += 1;
                    return Ok(Took::AskKey);
                }
                None => {
                    // Its sound is still to come (one that comes later than the keyframes
                    // passed over): the part starts where the sound packet the keyframe falls
                    // in will. (Started on the picture, the sound's first packet lay 0-21 ms
                    // in and was moved to 0: all of the sound that much early.)
                    let from = key_in_samples - (key_in_samples - self.grid).rem_euclid(AAC_FRAME);
                    let (rv, ra) = self.resume.take().unwrap_or((0, 0));
                    self.base = Some((from * 90_000 / rate - rv, from - ra));
                    out.start(&p)?;
                }
            }
            started = true;
        }
        let done = if started { Took::Started } else { Took::Done };
        let (bv, ba) = self.base.expect("set above");
        let (i, pts, tb) = if p.video {
            (0, p.pts - bv, VIDEO_TB)
        } else {
            (1 + p.track, p.pts - ba, (1, rate as i32))
        };
        if pts < 0 || pts <= self.last[i] {
            return Ok(done); // from before this part's start
        }
        if i != 0 {
            self.sound(out, i, &p, pts)?;
            return Ok(done);
        }
        if self.last[0] != i64::MIN {
            self.dur[0] = (pts - self.last[0]).clamp(1, 90_000);
        }
        self.last[0] = pts;
        // A picture: as long as the one before it.
        out.put(0, &p.data, pts, self.dur[0], tb, p.key)?;
        self.wrote = true;
        self.bytes += p.data.len() as u64;
        Ok(done)
    }

    /// Writes a sound packet (an AAC frame) into muxer stream `si` at `pts`, and keeps it
    /// for the next part of a split recording.
    fn sound(&mut self, out: &mut impl Sink, si: usize, q: &Arc<Pkt>, pts: i64) -> io::Result<()> {
        if self.last[si] != i64::MIN {
            self.dur[si] = (pts - self.last[si]).clamp(1, 48_000);
        }
        self.last[si] = pts;
        out.put(si, &q.data, pts, AAC_FRAME, (1, self.rate as i32), true)?;
        self.wrote = true;
        self.bytes += q.data.len() as u64;
        self.recent_audio.push_back(q.clone());
        if self.recent_audio.len() > self.held_max() {
            self.recent_audio.pop_front();
        }
        Ok(())
    }
}

/// How far (90 kHz) the pictures may end before the sound at a pause: a fifth of a second.
const PAUSE_SLACK: i64 = 18_000;

/// Keyframes a part passes over, at most, waiting for one whose sound packet has come.
const MAX_PASSED: u32 = 3;

#[cfg(test)]
mod tests {
    use super::*;

    /// What a part wrote: (stream, pts, keyframe, source packet's pts); and the stamps of the
    /// keyframes it started on.
    #[derive(Default)]
    struct Written(Vec<(usize, i64, bool, i64)>, Vec<i64>);

    impl Sink for Written {
        fn put(
            &mut self,
            stream: usize,
            data: &[u8],
            pts: i64,
            _length: i64,
            _tb: (i32, i32),
            key: bool,
        ) -> io::Result<()> {
            let src = i64::from_le_bytes(data[..8].try_into().unwrap());
            assert!(!self.1.is_empty(), "written before its start");
            self.0.push((stream, pts, key, src));
            Ok(())
        }

        fn start(&mut self, key: &Pkt) -> io::Result<()> {
            self.1.push(key.stamp);
            Ok(())
        }
    }

    fn pkt(video: bool, pts: i64, key: bool) -> Arc<Pkt> {
        Arc::new(Pkt {
            made: Instant::now(),
            video,
            track: 0,
            data: pts.to_le_bytes().to_vec(),
            pts,
            key,
            stamp: if video { pts + 7 } else { 0 },
        })
    }

    /// 30 fps pictures (a keyframe every second) and 48 kHz sound running 40 ms ahead of
    /// them, in the order they come, for `secs` seconds.
    fn program(secs: i64) -> Vec<Arc<Pkt>> {
        let mut v: Vec<(i64, Arc<Pkt>)> = Vec::new();
        for f in 0..secs * 30 {
            let pts = f * 3_000;
            v.push((pts * 1_000 / 90, pkt(true, pts, f % 30 == 0)));
        }
        for s in 0..secs * 48_000 / 1_024 {
            let pts = s * 1_024;
            // Comes 40 ms before the pictures of its time.
            v.push((pts * 1_000_000 / 48_000 - 40_000, pkt(false, pts, true)));
        }
        v.sort_by_key(|(at, _)| *at);
        v.into_iter().map(|(_, p)| p).collect()
    }

    /// Feeds the program through parts split every `s` seconds, as the destination's
    /// thread does; each part's writes.
    fn record(packets: Vec<Arc<Pkt>>, s: u64, n_extra: usize) -> Vec<Written> {
        let mut parts = vec![Written::default()];
        let mut part = Part::new(n_extra, 48_000);
        for p in packets {
            let mut p = Some(p);
            while let Some(q) = p.take() {
                let out = parts.last_mut().unwrap();
                match part.take(q, true, SplitAt { s, mb: 0 }, true, out).unwrap() {
                    Took::Split(k) => {
                        part = part.next();
                        parts.push(Written::default());
                        p = Some(k);
                    }
                    Took::AskKey => panic!("a keyframe was passed over"),
                    Took::Done | Took::Started => {}
                }
            }
        }
        parts
    }

    #[test]
    fn a_split_recording_loses_no_picture_and_no_sound() {
        let packets = program(5);
        let pictures = packets.iter().filter(|p| p.video).count();
        let sounds: Vec<i64> = packets.iter().filter(|p| !p.video).map(|p| p.pts).collect();
        let parts = record(packets, 2, 0);
        assert!(parts.len() >= 2, "it split");
        // Every picture in exactly one part, each part starting on a keyframe at 0.
        let mut seen = Vec::new();
        for w in &parts {
            let v: Vec<_> = w.0.iter().filter(|x| x.0 == 0).collect();
            assert!(v[0].2, "a part starts on a keyframe");
            // Said once, before anything is written, with that keyframe's own stamp.
            assert_eq!(w.1, [v[0].3 + 7]);
            seen.extend(v.iter().map(|x| x.3));
        }
        assert_eq!(seen.len(), pictures, "pictures in = pictures out");
        seen.dedup();
        assert_eq!(seen.len(), pictures, "no picture twice");
        // Every sound packet from the first one written on is in some part, and each
        // part's sound starts at 0 with the packet its first keyframe falls in.
        let mut heard: Vec<i64> = parts
            .iter()
            .flat_map(|w| w.0.iter().filter(|x| x.0 == 1).map(|x| x.3))
            .collect();
        heard.sort();
        heard.dedup();
        let from = heard[0];
        let want: Vec<i64> = sounds.into_iter().filter(|&p| p >= from).collect();
        assert_eq!(heard, want, "no sound packet lost at a split");
        for w in &parts[1..] {
            let first_sound = w.0.iter().find(|x| x.0 == 1).unwrap();
            assert_eq!(first_sound.1, 0);
            let key = w.0.iter().find(|x| x.0 == 0).unwrap();
            let key_in_samples = key.3 * 48_000 / 90_000;
            assert!(first_sound.3 <= key_in_samples && key_in_samples - first_sound.3 < 1_024);
        }
    }

    /// Sound that comes late, by less or more than the keyframes passed over make up for: the
    /// file's sound starts at 0 all the same, and as far from its pictures as it was stamped.
    #[test]
    fn sound_that_comes_late_is_in_its_place_from_the_start() {
        for late_ms in (0..=200).step_by(2).chain([400, 700]) {
            // A sound packet comes once its samples and the encoder's delay (a packet) are
            // there, `late_ms` later.
            let mut sounds = (0..150).map(|s| s * 1_024).peekable();
            let comes = |pts: i64| (pts + 2 * 1_024) * 1_000 / 48 + late_ms * 1_000;
            let mut part = Part::new(0, 48_000);
            let mut w = Written::default();
            let mut key = true;
            for f in 0..60 {
                let pts = f * 3_000;
                let mut now = Vec::new();
                while let Some(s) = sounds.next_if(|&s| comes(s) <= pts * 1_000 / 90) {
                    now.push(pkt(false, s, true));
                }
                now.push(pkt(true, pts, std::mem::take(&mut key)));
                for p in now {
                    let took = part.take(p, true, SplitAt::default(), true, &mut w);
                    key |= matches!(took.unwrap(), Took::AskKey);
                }
            }
            let of = |stream: usize| w.0.iter().filter(move |x| x.0 == stream);
            let first = of(1).next().expect("sound");
            assert_eq!(first.1, 0, "{late_ms} ms late");
            // How far each packet's time was moved, samples: the same for sound and pictures.
            let moved = first.3;
            assert!(of(1).all(|x| x.3 - x.1 == moved), "{late_ms} ms late");
            for x in of(0) {
                let by = (x.3 - x.1) * 48_000 / 90_000;
                assert!((by - moved).abs() <= 1, "{late_ms} ms late: {by}, {moved}");
            }
        }
    }

    /// A second sound track (its packets handed out before the first track's of the same
    /// time, as push_sound does) starts with the same packet as the first track, at 0, in
    /// every part.
    #[test]
    fn extra_tracks_start_with_the_first_in_every_part() {
        let mut packets = Vec::new();
        for p in program(5) {
            if !p.video {
                packets.push(Arc::new(Pkt {
                    made: p.made,
                    video: false,
                    track: 1,
                    data: p.data.clone(),
                    pts: p.pts,
                    key: true,
                    stamp: 0,
                }));
            }
            packets.push(p);
        }
        let parts = record(packets, 2, 1);
        assert!(parts.len() >= 2, "it split");
        for w in &parts {
            let first = |s: usize| *w.0.iter().find(|x| x.0 == s).unwrap();
            let (t1, t2) = (first(1), first(2));
            assert_eq!(t1.1, 0);
            assert_eq!(
                (t2.1, t2.3),
                (0, t1.3),
                "the second track starts with the first"
            );
        }
    }

    #[test]
    fn a_paused_part_carries_on_from_where_it_stopped() {
        let mut part = Part::new(0, 48_000);
        let mut w = Written::default();
        let none = SplitAt::default();
        for p in program(1) {
            part.take(p, true, none, true, &mut w).unwrap();
        }
        let (last_v, last_a) = (part.last[0], part.last[1]);
        part.pause();
        // After the pause the program goes on 10 s later: the part's time carries on.
        let later: Vec<Arc<Pkt>> = program(2)
            .into_iter()
            .map(|p| {
                pkt(
                    p.video,
                    p.pts + if p.video { 900_000 } else { 480_000 },
                    p.key,
                )
            })
            .collect();
        let n = w.0.len();
        for p in later {
            part.take(p, true, none, true, &mut w).unwrap();
        }
        let first_v = w.0[n..].iter().find(|x| x.0 == 0).unwrap();
        let first_a = w.0[n..].iter().find(|x| x.0 == 1).unwrap();
        assert_eq!(first_a.1, last_a + AAC_FRAME);
        assert!(first_v.1 >= last_v + 3_000 && first_v.1 < last_v + 3_000 + 3_000);
    }

    /// Paused before any sound was written (the part started on the pictures): after the
    /// pause the sound carries on from the pictures' time (its time was
    /// i64::MIN + 1024, and the sound was lost to the end of the file).
    #[test]
    fn a_part_paused_before_its_sound_carries_on_with_sound() {
        let mut part = Part::new(0, 48_000);
        let mut w = Written::default();
        let none = SplitAt::default();
        for p in program(1).into_iter().filter(|p| p.video) {
            part.take(p, true, none, false, &mut w).unwrap();
        }
        assert!(w.0.iter().all(|x| x.0 == 0), "pictures only");
        let last_v = part.last[0];
        part.pause();
        let later: Vec<Arc<Pkt>> = program(2)
            .into_iter()
            .map(|p| {
                pkt(
                    p.video,
                    p.pts + if p.video { 900_000 } else { 480_000 },
                    p.key,
                )
            })
            .collect();
        let n = w.0.len();
        for p in later {
            part.take(p, true, none, true, &mut w).unwrap();
        }
        let first_v = w.0[n..].iter().find(|x| x.0 == 0).unwrap();
        let first_a = w.0[n..]
            .iter()
            .find(|x| x.0 == 1)
            .expect("sound after the pause");
        assert_eq!(first_a.1, (last_v + 3_000) * 48_000 / 90_000);
        assert!(first_v.1 >= last_v + 3_000 && first_v.1 < last_v + 3_000 + 3_000);
    }

    /// A pause with the encoder ten pictures behind the sound: those are still the part's,
    /// what comes later isn't, and resumed before they came, the sound and the pictures go on
    /// together all the same.
    #[test]
    fn a_pause_waits_for_the_pictures_in_the_encoder() {
        let mut part = Part::new(0, 48_000);
        let mut w = Written::default();
        let mut wait = Vec::new();
        for p in program(1) {
            // The last ten pictures haven't come.
            if p.video && p.pts >= 20 * 3_000 {
                wait.push(p);
                continue;
            }
            part.take(p, true, SplitAt::default(), true, &mut w)
                .unwrap();
        }
        assert!(part.pictures_behind());
        assert!(wait.iter().all(|p| part.owes(p)));
        assert!(!part.owes(&pkt(true, 2 * 90_000, true)));
        assert!(!part.owes(&pkt(false, 0, true)), "sound is never late");
        let end = part.sound_end().unwrap();
        for p in wait {
            part.take(p, true, SplitAt::default(), true, &mut w)
                .unwrap();
        }
        assert!(!part.pictures_behind());

        // The same, resumed at once.
        let mut part = Part::new(0, 48_000);
        for p in program(1) {
            if !p.video || p.pts < 20 * 3_000 {
                part.take(p, true, SplitAt::default(), true, &mut w)
                    .unwrap();
            }
        }
        part.pause();
        let (v, a) = part.resume.unwrap();
        assert_eq!(v, end);
        assert_eq!(v, a * 90_000 / 48_000);
        assert!(!part.pictures_behind() && !part.owes(&pkt(true, 0, true)));
    }
}
