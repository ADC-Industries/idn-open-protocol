//! A group: one encode (video and audio) and the destinations it feeds.

use super::deep::{self, Bits};
use super::numbered::{self, Goes, Judged, Limits, Place};
use super::*;
use idn_open_protocol::color::{ColorConfig, Transfer};
use idn_sound::time::{SampleNo, at_rate};
use std::borrow::Cow;

impl Group {
    /// Sound is to be waited for at a file's start: the source has some, or it is too soon
    /// to tell (it comes a little after the pictures). A source without sound starts on
    /// its pictures at once, not three keyframes later.
    pub(super) fn expects_sound(&self) -> bool {
        self.heard_sound.load(Ordering::Relaxed) || self.started.elapsed() < Duration::from_secs(2)
    }
}

/// A frame's sound as its group encodes it: the frame's own, or converted to 48 kHz for a
/// group with streams. The frame itself is shared with the gateway's other groups, so
/// it isn't changed.
struct Sound<'a> {
    /// Planar float, one buffer per channel (may be empty); the frame's own, shared.
    audio: Cow<'a, [Samples]>,
    /// Its sample rate.
    rate: u32,
    /// The sound's own time against the frame's, 100 ns.
    shift: i64,
    /// The number of its first sample at `rate`, when the sound says it: its place then,
    /// and not the frame's time.
    first: Option<SampleNo>,
}

/// `f` with its picture dropped and its sound kept (the encoder fell behind): changed in
/// place when no other group shares it, else a frame of the sound alone in its place.
fn drop_picture_keep_sound(f: &mut Arc<Picture>) {
    if let Some(only) = Arc::get_mut(f) {
        only.f.planes = Default::default();
        only.f.width = 0;
        only.made = Arc::default();
    } else {
        let sound = TappedFrame::sound(
            f.audio.clone(),
            f.sample_rate,
            f.frame_rate,
            f.timecode,
            f.timestamp,
        )
        .with_account(f.account);
        *f = Arc::new(sound.into());
    }
}

impl Group {
    pub(super) fn push(&self, f: Arc<Picture>) {
        let mut q = self.input.lock_ok();
        if !f.planes.is_empty()
            && q.iter().filter(|x| !x.planes.is_empty()).count() >= MAX_WAITING_PICTURES
        {
            // Keep the oldest picture's audio, drop its picture.
            if let Some(old) = q.iter_mut().find(|x| !x.planes.is_empty()) {
                drop_picture_keep_sound(old);
                self.skipped.fetch_add(1, Ordering::Relaxed);
                *self.last_skip.lock_ok() = Some(Instant::now());
            }
        }
        if q.len() >= MAX_WAITING {
            q.pop_front();
        }
        q.push_back(f);
        self.ready.notify_one();
    }

    pub(super) fn distribute(&self, p: Pkt) {
        let p = Arc::new(p);
        let mut overflowed = false;
        for d in self.dests.lock_ok().iter() {
            overflowed |= d.offer(p.clone());
        }
        if overflowed {
            self.keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// Ends the group: a recording that still waits for its encoder's pictures stops before
    /// it does (one that sees only its group end takes it for a failure).
    pub(super) fn end(&self) {
        let mut leaving = self.leaving.lock_ok();
        for d in leaving.drain(..) {
            d.end();
        }
        self.stop.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }

    /// Stops `d`, taken out of the group as its last destination ([`stop_dest`]). A recording
    /// with an encoder of its own stops once the pictures that one holds are in it
    /// ([`give_held`](Self::give_held)).
    pub(super) fn stop_last(&self, d: &Arc<Dest>, stopped: &Mutex<Vec<Arc<Dest>>>) {
        let mut leaving = self.leaving.lock_ok();
        // (Under the lock `end` stops the group with: it takes this one, or is seen.)
        if !self.at_leisure || d.ended() || self.stop.load(Ordering::Relaxed) {
            drop(leaving);
            return stop_dest(d, stopped);
        }
        keep_stopped(d, stopped);
        leaving.push(d.clone());
        self.ready.notify_all();
    }

    /// A recording with an encoder of its own was stopped: the pictures the encoder holds go
    /// to it, and it ends. `true`: so does the group (an encoder takes no more after that).
    fn give_held(&self, st: &mut EncodeState) -> bool {
        let leaving = self.leaving.lock_ok().clone();
        if leaving.is_empty() {
            return false;
        }
        if let Some((e, _, _)) = st.venc.as_mut() {
            match e.finish() {
                Ok(out) => {
                    for p in Self::video_packets(st, out) {
                        let p = Arc::new(p);
                        for d in &leaving {
                            d.offer(p.clone());
                        }
                    }
                }
                Err(e) => log(&format!("gateway: a recording's last pictures: {e}")),
            }
        }
        true
    }

    /// Encodes until the gateway goes or no destination is left.
    pub(super) fn encode_loop(self: Arc<Self>, ff: Arc<Ffmpeg>) {
        // However this thread ends, a panic included, the group has ended: a destination
        // added later starts a new one (later recordings joined a group whose
        // thread had died, and were empty).
        struct Ended<'a>(&'a Group);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                self.0.end();
            }
        }
        let _ended = Ended(&self);
        let mut st = EncodeState::new(self.settings.audio_tracks.clamp(1, 8) as usize);
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if self.give_held(&mut st) {
                return;
            }
            let Some(live) = self.live_dests(&mut st.idle_since) else {
                return;
            };
            let Some(f) = self.next_frame() else {
                continue;
            };
            let Some(t0) = self.take_sound(&mut st, &f, live, Instant::now()) else {
                continue;
            };
            if f.planes.is_empty() {
                continue;
            }
            // Sizes without samples and no picture on the GPU to draw from: nothing to
            // encode (such pictures reached the encoder after a recording
            // stopped, and it panicked).
            #[cfg(feature = "gpu")]
            let on_gpu = f.gpu.is_some();
            #[cfg(not(feature = "gpu"))]
            let on_gpu = false;
            if !on_gpu && !f.planes.has_samples() {
                continue;
            }
            // Video: the GPU, at the wanted size.
            let (w, h) = fit(f.width, f.height, self.settings.size);
            if !self.open_video(&ff, &mut st, &f, (w, h)) {
                continue;
            }
            self.encode_picture(&mut st, &f, (w, h), t0, ff.cpu_fallback());
        }
    }

    /// `f`, which came at `now`, put on the output's time line and its sound encoded: the
    /// output's origin. `None`: the frame goes no further (nobody to encode for, its sound
    /// alone and left out, or no encoder for it).
    fn take_sound(
        &self,
        st: &mut EncodeState,
        f: &TappedFrame,
        live: bool,
        now: Instant,
    ) -> Option<i64> {
        self.judge_number(st, f, now);
        if !live {
            // (Its converters go on with the sound.)
            let _ = self.to_48k(st, f);
            self.keyframe.store(true, Ordering::Relaxed);
            // Nobody to encode for: no stop of the output's to take out after it.
            st.latest = None;
            return None;
        }
        if st.left_out && f.planes.is_empty() {
            // (Nor does its stamp move the time line.)
            return None;
        }
        let t0 = st.origin(f, self.settings.cut_stops, now);
        let t0 = self.follow_numbers(st, f, t0, now);
        let sound = self.to_48k(st, f);
        // A second's grace before silence stands in: the sound may come apart from
        // the pictures, and a little after them.
        let heard = *st.last_audio.get_or_insert_with(Instant::now);
        let rate = self.sound_rate(st, &sound);
        self.open_sound_early(st, f, t0, rate);
        let numbered = sound.first.is_some();
        if !self.encode_audio(st, f, &sound, t0, heard, rate) {
            return None;
        }
        if numbered {
            let end = st.aenc.as_ref().and_then(|a| Some((a.next_in()?, a.rate)));
            st.sound_end = end.map(|(end, rate)| (end, rate, now));
        }
        Some(t0)
    }

    /// Whether the number of `f`'s sound can be right ([`numbered::Numbers`]): sound whose
    /// number can't is left out ([`EncodeState::left_out`]), counted and said.
    fn judge_number(&self, st: &mut EncodeState, f: &TappedFrame, now: Instant) {
        st.left_out = false;
        let picture = !f.planes.is_empty();
        let len = f.audio.first().map_or(0, |c| c.len());
        let Some(account) = f.account.filter(|_| len > 0) else {
            st.picture_since |= picture;
            return;
        };
        let limits = self.number_limits();
        let block = (account.first, len);
        match st
            .numbers
            .judge(block, f.sample_rate, f.timestamp, now, &limits)
        {
            Judged::Taken => st.picture_since = false,
            Judged::Followed => st.picture_since |= picture,
            Judged::LeftOut => {
                st.picture_since |= picture;
                st.left_out = true;
                let n = self.sound_left_out.fetch_add(1, Ordering::Relaxed) + 1;
                st.numbers_said.log(
                    &format!(
                        "gateway: a block of sound left out: its number is far from the sound \
                         before it ({n} so far)"
                    ),
                    "left out",
                );
            }
        }
    }

    fn number_limits(&self) -> Limits {
        Limits {
            stay: self.settings.sound_step,
            ..Limits::default()
        }
    }

    /// The numbers of `f`'s sound stayed far from those before and are followed from this
    /// block on: where they go in the output's time line, whose origin is `t0`. Gives the
    /// origin, which moves only when the sound's whole clock did and no picture came to say
    /// so. Elsewhere nothing changes, but that numbers held in their place against the
    /// pictures' are taken as they are again once they fit.
    fn follow_numbers(&self, st: &mut EncodeState, f: &TappedFrame, t0: i64, now: Instant) -> i64 {
        let Some(account) = f.account.filter(|_| !st.left_out && !f.audio.is_empty()) else {
            return t0;
        };
        let shift = st.numbers.shift();
        let moved = st.numbers.moved();
        if moved.is_none() && shift == 0 {
            return t0;
        }
        let raw = f.sample_rate;
        // The rate the track is written at.
        let rate = if self.streams.load(Ordering::Relaxed) {
            48_000
        } else {
            raw
        };
        let limits = self.number_limits();
        let long = |t| numbered::samples(t, rate);
        let place = |n: SampleNo| numbered::pts(at_rate(n, raw, rate), t0, rate);
        let own = place(account.first);
        let next = st
            .aenc
            .as_ref()
            .filter(|a| a.rate == rate)
            .and_then(|a| a.next_in());
        let Some(agreed) = moved else {
            if next.is_some_and(|n| own.saturating_sub(n).saturating_abs() <= long(limits.stamp)) {
                st.numbers.set_shift(0);
                st.numbered_48k.forget();
            }
            return t0;
        };
        let stamp = numbered::number_at(f.timestamp, raw).saturating_add(agreed);
        let stamped = place(stamp);
        // Where this block would go, had the sound gone on all the while.
        let len = f.audio.first().map_or(0, |c| c.len()) as i64;
        let track = next.map(|next| {
            let due = match st.sound_end {
                Some((end, r, at)) if r == rate => {
                    let passed = numbered::samples(now.saturating_duration_since(at), rate);
                    end + passed - at_rate(len, raw, rate)
                }
                _ => next,
            };
            (next, due.max(next))
        });
        let near = (long(limits.near), long(limits.stamp), long(limits.ahead));
        let mut origin = t0;
        let shift = match (numbered::choose((own, stamped), track, near), track) {
            (Goes::ByStamp, _) => stamp.saturating_sub(account.first),
            (Goes::ByNumber, _) | (_, None) => 0,
            (Goes::OnTrack, Some((_, due))) => {
                let by = due.saturating_sub(own);
                if own.saturating_sub(stamped).saturating_abs() <= near.1 && !st.picture_since {
                    origin = st.move_origin(t0, by, rate);
                    0
                } else {
                    at_rate(by, rate, raw)
                }
            }
        };
        st.numbers.set_shift(shift);
        st.numbered_48k.forget();
        self.sound_moved.fetch_add(1, Ordering::Relaxed);
        let how = if origin != t0 {
            "the time line goes on by them"
        } else if shift != 0 {
            "the sound stays where it was against the pictures"
        } else {
            "as they are"
        };
        st.moves_said.log(
            &format!("gateway: the numbers of the sound moved and stayed there: followed, {how}"),
            "such",
        );
        origin
    }

    /// Whether any destination is still live; `None` when the group has ended.
    ///
    /// Ends a while after the last destination was removed (decided under the `dests`
    /// lock, where destinations join: none can join a group that ended). Every
    /// destination ended (a recording failed, its disk full) but not removed: nothing
    /// encoded for it (the encoder ran on for nobody); one added
    /// later starts on a keyframe.
    fn live_dests(&self, idle_since: &mut Option<Instant>) -> Option<bool> {
        let ds = self.dests.lock_ok();
        let live = ds.iter().any(|d| !d.ended());
        if ds.is_empty() {
            let t = *idle_since.get_or_insert_with(Instant::now);
            if t.elapsed() > Duration::from_secs(5) {
                self.stop.store(true, Ordering::Relaxed);
                return None;
            }
        } else {
            *idle_since = None;
        }
        Some(live)
    }

    /// The next frame waiting, after up to 200 ms for one when none is.
    fn next_frame(&self) -> Option<Arc<Picture>> {
        let mut q = self.input.lock_ok();
        if q.is_empty() {
            // A poisoned lock waits on.
            q = idn_common::sync::CondvarOk::wait_timeout_ok(
                &self.ready,
                q,
                Duration::from_millis(200),
            )
            .0;
        }
        q.pop_front()
    }

    /// `f`'s sound as this group encodes it. A group with streams sends 48 kHz (with
    /// recordings only while the sound is at 48 kHz): the sound converted when it
    /// comes at another rate, with its own time against the frame's.
    fn to_48k<'a>(&self, st: &mut EncodeState, f: &'a TappedFrame) -> Sound<'a> {
        // (Sound left out for its number: none.)
        let audio: &[Samples] = if st.left_out { &[] } else { f.audio.as_slice() };
        let mut sound = Sound {
            audio: Cow::Borrowed(audio),
            rate: f.sample_rate,
            shift: 0,
            first: f
                .account
                .filter(|_| !audio.is_empty())
                .map(|a| a.first.saturating_add(st.numbers.shift())),
        };
        if self.streams.load(Ordering::Relaxed) && f.sample_rate != 48_000 && f.sample_rate > 0 {
            if let Some(first) = sound.first {
                let made = st
                    .numbered_48k
                    .push(&f.audio, f.sample_rate, first, FILL_MOST_S);
                // (No converter for such a rate: by its timestamp, below.)
                sound.first = made.as_ref().map(|m| m.0);
                if let Some((_, out)) = made {
                    st.to_48k.reset();
                    sound.audio = Cow::Owned(Samples::share(out));
                    sound.rate = 48_000;
                    return sound;
                }
            }
            if !audio.is_empty() {
                // The block out starts where its sound was taken: before the input's end by
                // what the converter holds and its filter's delay (stamped as
                // the input, 0–480 frames read as drift, eased, and the sound settled ~5 ms
                // late).
                let (out, shift) = st.to_48k.convert(&f.audio, f.sample_rate);
                sound.shift = shift;
                sound.audio = Cow::Owned(Samples::share(out));
            }
            sound.rate = 48_000;
        }
        sound
    }

    /// The rate the sound comes at: a picture's own (48 kHz when it has no sound) says
    /// nothing, so pictures and silence keep the sound's (the first picture
    /// opened AAC at 48 kHz and the first sound reopened both encoders; a silence split a
    /// 96 kHz recording at 48 and back).
    fn sound_rate(&self, st: &mut EncodeState, sound: &Sound<'_>) -> u32 {
        if !sound.audio.is_empty() && sound.rate >= 8000 {
            st.sound_rate = Some(sound.rate);
        }
        st.sound_rate.unwrap_or_else(|| {
            if self.streams.load(Ordering::Relaxed) {
                48_000
            } else {
                // Not the machine's: an input's recording comes at the input's rate,
                // mostly 48 kHz (opened at the machine's 96, both
                // encoders reopened at the first sound); a program's gateway is told.
                match self.rate.load(Ordering::Relaxed) {
                    0 => 48_000,
                    hz => hz,
                }
            }
        })
    }

    /// The AAC encoders for every track at `rate`: the later tracks' opened first.
    fn open_aac(&self, tracks: usize, rate: u32) -> io::Result<(AacEncoder, Vec<AacEncoder>)> {
        let more: io::Result<Vec<AacEncoder>> = (1..tracks)
            .map(|_| AacEncoder::open(rate, self.settings.audio_kbps, true))
            .collect();
        AacEncoder::open(rate, self.settings.audio_kbps, true).and_then(|a| Ok((a, more?)))
    }

    /// Pictures and no sound yet: the AAC encoder opens now (at the sound's rate as far
    /// as it is known), so the pictures can start the file; waiting for the sound or the
    /// silence a second later, a source without sound lost its first second. Sound at
    /// another rate opens it again.
    ///
    /// The sound track starts with this picture (`t0` the output's origin): sound that
    /// begins later is preceded by silence from here on, as after a stop of the sound
    /// (its clock started with the first sound instead, and a recording whose sound came
    /// 0.9 s after its pictures began with a hole of that length).
    fn open_sound_early(&self, st: &mut EncodeState, f: &TappedFrame, t0: i64, rate: u32) {
        if st.aenc.is_none()
            && !f.planes.is_empty()
            && let Ok((mut a, mut more)) = self.open_aac(st.tracks, rate)
        {
            let start = in_samples(f.timestamp - t0, rate).max(0);
            a.sync_to(start, 0);
            for e in &mut more {
                e.sync_to(start, 0);
            }
            st.aenc = Some(a);
            st.extra = more;
        }
    }

    /// Audio (`sound`, `f`'s as this group has it): AAC, lined up with the video by
    /// timestamp; silence when the output has sent no sound for a second, so platforms
    /// get audio. `false` when the frame goes no further (the AAC encoder failed to open).
    fn encode_audio(
        &self,
        st: &mut EncodeState,
        f: &TappedFrame,
        sound: &Sound<'_>,
        t0: i64,
        heard: Instant,
        rate: u32,
    ) -> bool {
        let due = !sound.audio.is_empty()
            || (!f.planes.is_empty() && heard.elapsed() > Duration::from_secs(1));
        if !due {
            return true;
        }
        if st.aenc.as_ref().is_none_or(|a| a.rate != rate) {
            match self.open_aac(st.tracks, rate) {
                Ok((a, more)) => {
                    st.aenc = Some(a);
                    st.extra = more;
                    st.venc = None; // new parameters: reopen both, then the muxers
                }
                Err(e) => {
                    log(&format!("gateway: AAC encoder failed: {e}"));
                    return false;
                }
            }
        }
        if let Some(first) = sound.first {
            self.encode_numbered(st, sound, first, t0, rate);
            return true;
        }
        let pts = in_samples(f.timestamp + sound.shift - t0, rate);
        // No sound from the output for a second: silence, so platforms get audio.
        let silence;
        let mut eased: Vec<Vec<f32>> = Vec::new();
        let channels: Vec<&[f32]> = if sound.audio.is_empty() {
            let a = st.aenc.as_mut().unwrap();
            let pts = pts.max(0);
            let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
            // The sound stopped a second ago and silence starts now: that second is
            // silence too. (The clock jumped over it instead: a hole of a second in
            // the sound's timestamps, which a file doesn't keep. An input's own
            // recording had its sound 0.98 s ahead of its pictures from a loss of the
            // input to the file's end.) A longer hole (the
            // pictures stopped too, and their stamps went on) is jumped as before.
            let missed = gap_to_fill(a.synced(), a.drift(pts), rate);
            if missed == 0 {
                a.sync_to(pts, rate as i64 / 10);
                for e in &mut st.extra {
                    e.sync_to(pts, rate as i64 / 10);
                }
            }
            silence = vec![0f32; missed + silence_len(rate, fps, a.drift(pts) + missed as i64)];
            // The 48 kHz conversion started again with the sound (what
            // it held came out ahead of the sound's new start).
            st.to_48k.reset();
            st.numbered_48k.forget();
            st.realign = true;
            self.sound_move_us.store(0, Ordering::Relaxed);
            vec![&silence, &silence]
        } else {
            st.last_audio = Some(Instant::now());
            self.heard_sound.store(true, Ordering::Relaxed);
            let (realigned, skip) = st.line_up_sound(pts, rate);
            // All of the block is from before its place (sound that began before the first
            // picture): the next one's start is left out too, until the sound is there.
            if skip > sound.audio.first().map_or(0, |c| c.len()) {
                st.realign = true;
            }
            // Easing: the sound a thousandth longer or shorter (1.7 cents; at 1%,
            // 17 cents was heard on held notes): 1 ms a second.
            if !realigned
                && let Some(n) = sound.audio.first().map(|c| c.len()).filter(|&n| n >= 100)
            {
                let m = st.easing.take(n);
                if m != n {
                    eased = sound.audio.iter().map(|ch| stretch(ch, m)).collect();
                }
            }
            self.sound_move_us
                .store(st.easing.owed_us(rate), Ordering::Relaxed);
            // Each later track: aligned or kept in step exactly as the first.
            for e in &mut st.extra {
                if realigned {
                    e.align(pts);
                } else {
                    e.sync_to(pts, rate as i64 / 10);
                }
            }
            if eased.is_empty() {
                sound
                    .audio
                    .iter()
                    .map(|c| &c[skip.min(c.len())..])
                    .collect()
            } else {
                eased.iter().map(Vec::as_slice).collect()
            }
        };
        self.push_sound(st, &channels);
        true
    }

    /// Sound that says the number of its first sample, `first` (`rate` is the encoders'):
    /// placed by that alone, every track alike. Nothing is eased or lined up: the numbers
    /// are exact.
    fn encode_numbered(
        &self,
        st: &mut EncodeState,
        sound: &Sound<'_>,
        first: SampleNo,
        t0: i64,
        rate: u32,
    ) {
        let now = Instant::now();
        self.heard_sound.store(true, Ordering::Relaxed);
        self.sound_move_us.store(0, Ordering::Relaxed);
        st.easing.clear(now);
        // (Sound without numbers after this is lined up afresh.)
        st.realign = true;
        let Some(a) = st.aenc.as_ref() else { return };
        let (next, left) = (a.next_in(), a.left_in_frame());
        let len = sound.audio.first().map_or(0, |c| c.len());
        let at = numbered::pts(first, t0, rate);
        let skip = match numbered::place(next, at, len, FILL_MOST_S * i64::from(rate)) {
            // (Sound that isn't written doesn't keep the silence away that stands in.)
            Place::There => return,
            Place::On { silence, skip } => {
                self.push_silence(st, silence);
                skip
            }
            Place::Jump => {
                // What is queued keeps its place: its frame is filled up first.
                self.push_silence(st, left);
                for e in st.aenc.iter_mut().chain(&mut st.extra) {
                    e.jump_to(at);
                }
                0
            }
        };
        st.last_audio = Some(now);
        let channels: Vec<&[f32]> = sound
            .audio
            .iter()
            .map(|c| &c[skip.min(c.len())..])
            .collect();
        self.push_sound(st, &channels);
    }

    /// `n` samples of silence into every track.
    fn push_silence(&self, st: &mut EncodeState, n: usize) {
        if n > 0 {
            let quiet = vec![0f32; n];
            self.push_sound(st, &[&quiet[..], &quiet[..]]);
        }
    }

    /// One block of sound into every track's encoder (the later tracks first) and its
    /// packets out to the destinations.
    fn push_sound(&self, st: &mut EncodeState, channels: &[&[f32]]) {
        // The later tracks' channels: 3–4, 5–6, … (one alone: mono; none: silence).
        let n = channels.first().map_or(0, |c| c.len());
        let quiet = vec![0f32; n];
        for (k, e) in st.extra.iter_mut().enumerate() {
            let (l, r) = (channels.get(2 * k + 2), channels.get(2 * k + 3));
            let pair: [&[f32]; 2] = match (l, r) {
                (Some(l), Some(r)) => [l, r],
                (Some(l), None) => [l, l],
                _ => [&quiet, &quiet],
            };
            match e.push(&pair) {
                Ok(pkts) => {
                    for (data, pts) in pkts {
                        self.distribute(Pkt {
                            made: Instant::now(),
                            video: false,
                            track: k + 1,
                            data,
                            pts,
                            key: true,
                            stamp: 0,
                        });
                    }
                }
                Err(e) => {
                    st.aac_said
                        .log(&format!("gateway: AAC track {}: {e}", k + 2), "errors");
                }
            }
        }
        match st.aenc.as_mut().unwrap().push(channels) {
            Ok(pkts) => {
                for (data, pts) in pkts {
                    self.distribute(Pkt {
                        made: Instant::now(),
                        video: false,
                        track: 0,
                        data,
                        pts,
                        key: true,
                        stamp: 0,
                    });
                }
            }
            Err(e) => {
                st.aac_said.log(&format!("gateway: AAC: {e}"), "errors");
            }
        }
    }

    /// The time between key frames.
    pub(super) fn key_every(&self) -> Duration {
        if self.at_leisure {
            self.settings.recording_keyframe
        } else {
            self.settings.keyframe_interval
        }
    }

    /// The video encoder (re)opened when there is none, the size changed or only the bit
    /// rate did. `false` when this frame goes no further.
    fn open_video(
        &self,
        ff: &Ffmpeg,
        st: &mut EncodeState,
        f: &TappedFrame,
        (w, h): (usize, usize),
    ) -> bool {
        let wanted = self.bitrate.load(Ordering::Relaxed);
        let deep = deep::is_deep(f);
        let ten_bits = !self.sdr_only.load(Ordering::Relaxed) && self.settings.bits != Bits::Eight;
        if st.venc.is_some() {
            // Of an HDR program a picture without 16 bits isn't one of its own (the source
            // stopped sending them): not for the 10-bit encoder, but for an 8-bit one, and
            // back once they come again. An SDR one is the same picture in 16 bits, and an
            // SDR encode keeps the depth it began with.
            let hdr = ten_bits && deep::hdr_of(f).is_some();
            let by_depth = if st.ten_bit_sdr() {
                Depth::Keep
            } else {
                st.enc.depth(deep, hdr)
            };
            match by_depth {
                Depth::Keep => {}
                Depth::Drop => return false,
                Depth::Reopen => {
                    log(if st.enc.open_is_hdr() {
                        "gateway: pictures without 16-bit planes: the encoder opened again in 8 bits"
                    } else {
                        "gateway: 16-bit pictures again: the encoder opened again in 10 bits"
                    });
                    st.venc = None;
                }
            }
        }
        // The video says its pictures' colours: others get an encoder of their own.
        if let Some(open) = st.colour.filter(|_| st.venc.is_some()) {
            let now = self.colour_for(f, deep, st.enc.open_is_hdr());
            let same = deep::same_colours(&open, &now);
            match st.enc.colours(same, open.transfer == now.transfer) {
                Depth::Keep => {}
                Depth::Drop => return false,
                Depth::Reopen => {
                    log("gateway: the pictures' colours changed: the encoder opened again in them");
                    st.venc = None;
                }
            }
        }
        // Only the bit rate changed (an adaptive stream): a new encoder, the same stream.
        let rate_only = st
            .venc
            .as_ref()
            .is_some_and(|v| v.1 == (w, h) && v.2 != wanted);
        if !(st.venc.as_ref().is_none_or(|v| v.1 != (w, h)) || rate_only) {
            return true;
        }
        // The encoder failed a moment ago: opened again after a wait, not for each picture
        // (the sound goes on meanwhile).
        if !rate_only && st.retry_at.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
        // Pictures above 8 bits: 10 bits, in their own colours (HDR ones: BT.2100). At a new
        // bit rate: as the stream is.
        let ten = if rate_only {
            st.enc.open_is_hdr()
        } else {
            let wants = deep || (self.settings.bits == Bits::Ten && deep::hdr_of(f).is_none());
            ten_bits && wants && st.enc.ten_bit_allowed()
        };
        let colour = st
            .colour
            .filter(|_| rate_only)
            .unwrap_or_else(|| self.colour_for(f, deep, ten));
        let cfg = EncoderConfig {
            codec: self.settings.codec,
            width: w,
            height: h,
            frame_rate: f.frame_rate,
            bitrate: wanted,
            keyframe_interval: (fps * self.key_every().as_secs_f64()).round().max(1.0) as u32,
            color: colour,
            ..Default::default()
        };
        // Pictures on the application's GPU: an encoder on that device where
        // there is one (Windows: Direct3D 12), else the usual one (§E.27).
        #[cfg(feature = "gpu")]
        let on_gpu = f
            .gpu
            .as_ref()
            .filter(|_| st.enc.may_open_on_gpu(ten))
            .filter(|_| Encoding::may_draw_on_gpu(deep && deep::hdr_of(f).is_some()))
            .and(f.gpu_hand.as_ref())
            .and_then(|hand| crate::open_encoder_for_files_on_gpu(ff, &cfg, hand, self.at_leisure));
        #[cfg(not(feature = "gpu"))]
        let on_gpu = None;
        let side = st.enc.side(rate_only);
        let mut cpu = st.enc.on_cpu();
        let opened = match (on_gpu, ten) {
            (_, true) => {
                // (A running stream keeps its codec, which may not be the one asked for.)
                let running = rate_only
                    .then(|| self.params.lock_ok().as_ref().and_then(|s| s.video.codec()))
                    .flatten();
                let t = colour.transfer;
                crate::open_encoder_for_files_hdr(ff, &cfg, t, self.at_leisure, running)
            }
            (Some(e), false) => {
                cpu = false;
                Ok(e)
            }
            (None, false) => {
                crate::open_encoder_for_files_on(ff, &cfg, side, self.at_leisure).map(|(e, c)| {
                    cpu = c;
                    e
                })
            }
        };
        if opened.is_ok() {
            st.enc.opened(ten, cpu);
            st.colour = Some(colour);
        }
        match opened {
            Ok(e) if rate_only => {
                // Not every GPU encoder takes a new rate as it runs; a new one
                // does, on all. Its parameter sets may differ (the rate is in
                // them): they go in band, in front of its first keyframe.
                let old = self.params.lock_ok().as_ref().map(|s| s.video.extradata());
                let new = e.parameters().map(|p| p.extradata()).unwrap_or_default();
                st.headers = (old.as_deref() != Some(&new[..]) && annex_b(&new)).then_some(new);
                st.venc = Some((e.encoder, (w, h), wanted));
                st.enc.installed(ten);
                self.keyframe.store(true, Ordering::Relaxed);
                st.pending_pts.clear();
            }
            Err(e) if rate_only => {
                log(&format!("gateway: a new bit rate: {e}"));
                let v = st.venc.as_mut().unwrap();
                v.2 = wanted; // not tried again until the rate changes again
            }
            Ok(e) => {
                let vp = match e.parameters() {
                    Ok(p) => p,
                    Err(e) => {
                        log(&format!("gateway: the video encoder's parameters: {e}"));
                        self.video_failed(st, true);
                        return false;
                    }
                };
                let Some(a) = st.aenc.as_ref() else {
                    return false;
                };
                let Ok(ap) = a.parameters() else { return false };
                let Ok(extra_audio) = st
                    .extra
                    .iter()
                    .map(|e| e.parameters())
                    .collect::<io::Result<Vec<_>>>()
                else {
                    return false;
                };
                st.version += 1;
                *self.params.lock_ok() = Some(Arc::new(Streams {
                    video: vp,
                    audio: ap,
                    extra_audio,
                    audio_rate: a.rate,
                    frame_rate: f.frame_rate,
                    version: st.version,
                }));
                st.venc = Some((e.encoder, (w, h), wanted));
                st.enc.installed(ten);
                st.headers = None;
                self.keyframe.store(true, Ordering::Relaxed);
                st.pending_pts.clear();
            }
            Err(e) if ten => {
                log(&format!(
                    "gateway: no 10-bit encoder for these pictures ({e}): {} in 8 bits, SDR",
                    self.settings.codec.name()
                ));
                st.enc.ten_bit_open_failed();
                return false;
            }
            Err(e) => {
                log(&format!(
                    "gateway: {} encoder failed: {e}",
                    self.settings.codec.name()
                ));
                self.video_failed(st, true);
                return false;
            }
        }
        true
    }

    /// The colours an encoder says for `f`: the picture's own; SDR's where an HDR one goes to
    /// an 8-bit encoder (`ten`: not one), brought to SDR ([`encode_sdr`](Self::encode_sdr)),
    /// and where an HDR output's comes in 8 bits only (its 8-bit program is SDR).
    fn colour_for(&self, f: &TappedFrame, deep: bool, ten: bool) -> ColorConfig {
        let hdr = deep::hdr_of(f).is_some();
        if !ten && hdr && (deep || self.hdr.lock_ok().is_some()) {
            ColorConfig::default()
        } else {
            f.color
        }
    }

    /// The video encoder failed: to open (`opening`), or on a picture. Several times in a
    /// row with no picture out, the destinations show that no encoder works; then, and
    /// after each failed open, it is opened again only after a wait.
    fn video_failed(&self, st: &mut EncodeState, opening: bool) {
        let trouble = st.enc.failed();
        if trouble {
            for d in self.dests.lock_ok().iter() {
                d.set_no_encoder(true);
            }
        }
        if opening || trouble {
            st.retry_at = Some(Instant::now() + ENCODER_RETRY);
        }
    }

    /// One picture into the open video encoder: its pts (90 kHz, rising), a keyframe
    /// when one is asked for, its closed captions, then the 10-bit or the 8-bit path.
    fn encode_picture(
        &self,
        st: &mut EncodeState,
        f: &Picture,
        (w, h): (usize, usize),
        t0: i64,
        ff_cpu_fallback: bool,
    ) {
        let mut pts = (f.timestamp - t0).max(0) * 9 / 1000;
        if pts <= st.last_vpts {
            pts = st.last_vpts + 1;
        }
        st.last_vpts = pts;
        st.pending_pts.push_back((pts, f.timestamp));
        let force = self.keyframe.swap(false, Ordering::Relaxed);
        let (e, _, _) = st.venc.as_mut().unwrap();
        // Closed captions with the picture, into the video (switcher §S.29).
        e.captions_next(&f.captions);
        if st.enc.open_is_hdr() {
            self.encode_ten(st, f, pts, force, (w, h));
            return;
        }
        self.encode_sdr(st, f, pts, force, (w, h), ff_cpu_fallback);
    }

    /// 10 bits (R.24), in the colours the encoder was opened for (`open_video` sees to that:
    /// they aren't converted here). On the application's GPU: drawn into the encoder there,
    /// scaled on the way; else its samples in 16 bits ([`deep::planes16`]), scaled when the
    /// output has a size of its own. Three errors in a row and the output goes on in 8 bits;
    /// before that the encoder opens again.
    fn encode_ten(
        &self,
        st: &mut EncodeState,
        f: &Picture,
        pts: i64,
        force: bool,
        (w, h): (usize, usize),
    ) {
        let (e, _, _) = st.venc.as_mut().unwrap();
        #[cfg(feature = "gpu")]
        let on_gpu = match (&f.gpu, &f.gpu_hand) {
            (Some(pic), Some(hand)) => e.encode_gpu(pic, hand, pts, force),
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let on_gpu: Option<io::Result<Vec<idn_open_protocol::codec::Encoded>>> = None;
        let r = match on_gpu {
            Some(r) => r,
            None => {
                let kept = deep::Kept16 {
                    scaler: &mut st.scaler16,
                    scaled: &mut st.scaled16,
                    #[cfg(feature = "gpu")]
                    hand: f.gpu_hand.as_ref(),
                    #[cfg(feature = "gpu")]
                    down: &st.down,
                };
                match deep::planes16(f, (w, h), kept) {
                    Some(Ok(p)) => e.encode16(&p, pts, force),
                    // (`None`: on the GPU only, and on which isn't known any more.)
                    no => {
                        if let Some(Err(err)) = no {
                            log(&format!("gateway: a picture's 16 bits: {err}"));
                        }
                        self.drop_picture(&mut st.pending_pts, force);
                        return;
                    }
                }
            }
        };
        match r {
            Ok(out) => {
                st.enc.ten_bit_encoded(!out.is_empty());
                self.send_video(st, out);
            }
            Err(err) => {
                if st.enc.ten_bit_encode_failed() {
                    log(&format!(
                        "gateway: video encode (10-bit): {err}; 8 bits, SDR, from now"
                    ));
                } else {
                    log(&format!(
                        "gateway: video encode (10-bit): {err}; the encoder opened again"
                    ));
                }
                st.venc = None;
            }
        }
    }

    /// 8 bits. On the application's GPU (§E.27): drawn into the encoder there, scaled on
    /// the way; else its samples (read back when it came without them), scaled here when
    /// the output has a size of its own: each made once for all the gateway's encodes
    /// ([`Made`]).
    fn encode_sdr(
        &self,
        st: &mut EncodeState,
        f: &Picture,
        pts: i64,
        force: bool,
        (w, h): (usize, usize),
        ff_cpu_fallback: bool,
    ) {
        let (e, _, _) = st.venc.as_mut().unwrap();
        // An HDR picture in 8 bits (an RTMP H.264 stream, no 10-bit encoder): its 8-bit
        // planes are PQ/HLG-coded, so tone-mapped to SDR BT.709 first, as SDR screens
        // show it. Such a picture is never drawn into the encoder on the GPU
        // (`Encoding::may_draw_on_gpu`).
        let hdr_now = deep::hdr_of(f).filter(|_| deep::is_deep(f));
        #[cfg(feature = "gpu")]
        let on_gpu = match (&f.gpu, &f.gpu_hand) {
            (Some(pic), Some(hand)) if Encoding::may_draw_on_gpu(hdr_now.is_some()) => {
                // (Deeper than the encoder: rounded there first.)
                let eight = st.rounder.eight(&f.made, pic, hand);
                eight.and_then(|pic| e.encode_gpu(&pic, hand, pts, force))
            }
            _ => None,
        };
        #[cfg(not(feature = "gpu"))]
        let on_gpu: Option<io::Result<Vec<idn_open_protocol::codec::Encoded>>> = None;
        let result = match on_gpu {
            Some(r) => r,
            None => {
                // The picture's samples (only its planes are copied or made: the frame
                // is shared with the gateway's other groups).
                #[cfg(feature = "gpu")]
                let planes = match (&f.gpu, &f.gpu_hand) {
                    (Some(pic), Some(hand)) if !f.planes.has_samples() => {
                        let read = f.made.eight.get((Step::Own, None), || {
                            crate::gpu_planes::read_back(f.planes.made(), pic, hand, &st.down)
                        });
                        match read {
                            Ok(r) => r,
                            Err(e) => {
                                log(&format!("gateway: reading a picture back: {e}"));
                                self.drop_picture(&mut st.pending_pts, force);
                                return;
                            }
                        }
                    }
                    // On the GPU only, and on which isn't known any more: nothing to read
                    // it back with.
                    (Some(_), None) if !f.planes.has_samples() => {
                        self.drop_picture(&mut st.pending_pts, force);
                        return;
                    }
                    _ => f.planes.made().clone(),
                };
                #[cfg(not(feature = "gpu"))]
                let planes = f.planes.made().clone();
                let step = hdr_now.map_or(Step::Own, Step::Sdr);
                let planes = match hdr_now {
                    // (Making it can't fail.)
                    Some(t) => f
                        .made
                        .eight
                        .get((step, None), || {
                            Ok(hdr_to_sdr(&planes, f.width, f.height, f.layout, t))
                        })
                        .unwrap_or_default(),
                    None => planes,
                };
                let planes = if (w, h) == (f.width, f.height) {
                    planes
                } else {
                    let scaled = f.made.eight.get((step, Some((w, h))), || {
                        scale_planes(&planes, f.layout, w, h, &mut st.scaler, &mut st.scaled)
                    });
                    match scaled {
                        Ok(p) => p,
                        Err(e) => {
                            log(&format!("gateway: scaling: {e}"));
                            // As the 16-bit path: this picture's pts out, and a
                            // keyframe asked for still asked for.
                            self.drop_picture(&mut st.pending_pts, force);
                            return;
                        }
                    }
                };
                e.encode(&planes, f.layout, pts, force)
            }
        };
        match result {
            Ok(out) => {
                st.enc.eight_bit_encoded(!out.is_empty());
                self.send_video(st, out)
            }
            Err(err) => {
                log(&format!("gateway: video encode: {err}"));
                st.venc = None;
                if st.enc.eight_bit_encode_failed(ff_cpu_fallback) {
                    log("gateway: the GPU's encoder keeps failing: the CPU's instead");
                } else {
                    self.video_failed(st, false);
                }
            }
        }
    }

    /// A picture not encoded after all: its pts out of the queue, and a keyframe asked
    /// for still asked for.
    fn drop_picture(&self, pending_pts: &mut VecDeque<(i64, i64)>, force: bool) {
        pending_pts.pop_back();
        if force {
            self.keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// The video packets out to the destinations, each with its picture's pts; the new
    /// encoder's parameter sets in front of the first keyframe after a change of bit
    /// rate.
    fn send_video(&self, st: &mut EncodeState, out: Vec<idn_open_protocol::codec::Encoded>) {
        // A picture came out: the encoder works (again).
        if !out.is_empty() && st.enc.picture_out() {
            st.retry_at = None;
            for d in self.dests.lock_ok().iter() {
                d.set_no_encoder(false);
            }
        }
        for p in Self::video_packets(st, out) {
            self.distribute(p);
        }
    }

    /// The encoder's access units as packets, each with its picture's pts and stamp.
    fn video_packets(
        st: &mut EncodeState,
        out: Vec<idn_open_protocol::codec::Encoded>,
    ) -> Vec<Pkt> {
        let mut made = Vec::with_capacity(out.len());
        for p in out {
            let mut stamp = st.last_picture_ts.unwrap_or(0);
            let pts = match p.pts {
                // The encoder says which picture it is of: those before it gave nothing
                // (taken in order, a picture the encoder dropped shifted every later
                // time by one picture).
                Some(t) => {
                    while let Some(&(q, at)) = st.pending_pts.front() {
                        if q > t {
                            break;
                        }
                        stamp = at;
                        st.pending_pts.pop_front();
                    }
                    t
                }
                None => match st.pending_pts.pop_front() {
                    Some((pts, at)) => {
                        stamp = at;
                        pts
                    }
                    None => st.last_vpts,
                },
            };
            let data = match st.headers.take_if(|_| p.keyframe) {
                Some(mut hd) => {
                    hd.extend_from_slice(&p.data);
                    hd
                }
                None => p.data,
            };
            made.push(Pkt {
                made: Instant::now(),
                video: true,
                track: 0,
                data,
                pts,
                key: p.keyframe,
                stamp,
            });
        }
        made
    }
}

/// A time since the output's origin (100 ns) in samples at `rate`, below zero before it. (Sound
/// from before the origin was taken for sound of the origin: all of it was that much late, and
/// brought back by 1 ms a second.)
fn in_samples(t: i64, rate: u32) -> i64 {
    (i128::from(t) * i128::from(rate)).div_euclid(10_000_000) as i64
}

/// Silence starting where the sound stopped a while ago: the samples missed since, to
/// fill in before it (the sample clock `drift` samples ahead of the silence's time: behind
/// it by more than the 100 ms its timestamps may jitter, and by [`FILL_MOST_S`] at most), else 0 (the
/// clock not lined up yet, in step, or further off: lined up by a jump).
fn gap_to_fill(synced: bool, drift: i64, rate: u32) -> usize {
    let behind = -drift;
    if synced && behind > rate as i64 / 10 && behind <= FILL_MOST_S * rate as i64 {
        behind as usize
    } else {
        0
    }
}

/// Samples of silence for one picture's time at `fps`: a picture's worth, less how far
/// the encoder's sample clock is ahead of the picture's timestamp (`drift`), so that the
/// count follows the pictures' timestamps exactly in the long run (a block truncated to
/// 800 samples at 59.94 fell 48 a second behind until the clock jumped, leaving a hole).
fn silence_len(rate: u32, fps: f64, drift: i64) -> usize {
    let per = (rate as f64 / fps.max(1.0)).round() as i64;
    (per - drift).clamp(0, 2 * per) as usize
}

/// What the encode loop keeps from frame to frame.
///
/// The fields are in the reverse of the order they were made in, so they are dropped
/// (the encoders, scalers and frames freed) last made, first freed.
struct EncodeState {
    idle_since: Option<Instant>,
    /// The pts and the own stamp of the pictures in the video encoder, oldest first.
    pending_pts: VecDeque<(i64, i64)>,
    /// The parameters' version, handed to the muxers with them.
    version: u64,
    /// A small lasting step being eased out (see `line_up_sound`).
    easing: Easing,
    /// The rate the sound last came at.
    sound_rate: Option<u32>,
    /// Streams go out at 48 kHz whatever the program's rate (§N.40): sound at another
    /// rate converted for them (a sinc filter: not the nearest-sample conversion a
    /// preview uses). A gateway only recording keeps its rate.
    to_48k: crate::opus_feed::To48k,
    /// The same for sound that says its numbers.
    numbered_48k: numbered::To48k,
    /// Whether the sound's numbers can be right, and what was said of those that can't.
    numbers: numbered::Numbers,
    numbers_said: idn_open_protocol::log::Throttle,
    moves_said: idn_open_protocol::log::Throttle,
    /// The sound of the frame in hand is left out for its number.
    left_out: bool,
    /// A picture came since the last sound taken for its number.
    picture_since: bool,
    /// Where the track was after the last numbered sound (samples at a rate), and when.
    sound_end: Option<(i64, u32, Instant)>,
    /// Sound to be lined up exactly with its timestamp: the first, and after silence.
    realign: bool,
    last_audio: Option<Instant>,
    last_vpts: i64,
    t0: Option<i64>,
    /// The latest picture's stamp (100 ns), to catch the stamps stepping back.
    last_picture_ts: Option<i64>,
    /// The latest stamp of any frame (100 ns) and when it came, to catch the stamps
    /// stepping forward.
    latest: Option<(i64, Instant)>,
    /// The latest stamp of a frame with sound, and the latest time its sound went on to.
    sound_ts: Option<i64>,
    sound_to: Option<i64>,
    /// (And for an HDR output's 16-bit pictures.)
    scaled16: Option<Frame>,
    scaler16: Option<Scaler>,
    scaled: Option<Frame>,
    scaler: Option<Scaler>,
    /// Read-back buffers, for pictures on the GPU the encoder can't take there.
    #[cfg(feature = "gpu")]
    down: idn_open_protocol::gpu::ReadBuffers,
    /// Rounds deeper pictures on the GPU for an encoder of 8 bits.
    #[cfg(feature = "gpu")]
    rounder: super::picture::Rounder,
    tracks: usize,
    /// The second and later tracks' encoders, fed in step with the first.
    extra: Vec<AacEncoder>,
    aenc: Option<AacEncoder>,
    /// Its errors, said now and then (one that takes nothing any more fails at every block).
    aac_said: idn_open_protocol::log::Throttle,
    /// After a change of bit rate: the new encoder's parameter sets, to go in front of
    /// its first keyframe (the destinations keep their connection and header).
    headers: Option<Vec<u8>>,
    /// Which video encoder opens and how it falls back.
    enc: Encoding,
    /// The colours the open encoder was opened for (its pictures').
    colour: Option<ColorConfig>,
    /// After a failure: the video encoder isn't opened again before this.
    retry_at: Option<Instant>,
    venc: Option<OpenEncoder>,
}

/// Encode errors in a row (or failures of any kind in a row) that move the video on: 10
/// bits to 8, the GPU's encoder to the CPU's, the destinations shown as retrying.
const ERRORS_IN_A_ROW: u32 = 3;

/// Pictures in a row without 16-bit planes that a 10-bit encoder leaves out before it gives
/// way to an 8-bit one: a recording goes on in a new part then.
const PLAIN_LEFT_OUT: u32 = 5;

/// Pictures in a row with 16-bit planes that bring the 10-bit encoder back.
const DEEP_AGAIN: u32 = 30;

/// The wait before a video encoder that failed is opened again.
const ENCODER_RETRY: Duration = Duration::from_secs(1);

/// A step back in the pictures' stamps (100 ns) past which the output's time carries on
/// from its latest instead ([`EncodeState::origin`]): the sound's own tolerance (a tenth
/// of a second), past which it was moved back and dropped.
const STEP_BACK: i64 = 1_000_000;

/// A step forward in the stamps (100 ns) past which it is looked at
/// ([`EncodeState::origin`]): half a second. Under it, a busy machine's late frames.
const STEP_FORWARD: i64 = 5_000_000;

/// Which video encoder a group opens and how it falls back: each change allowed is one
/// of the methods below.
///
/// - Pictures above 8 bits go to a 10-bit encoder ([`TenBit`]) until it fails
///   to open or fails [`ERRORS_IN_A_ROW`] encodes in a row; then 8 bits, SDR, for good.
/// - 8 bits go to the GPU's encoder or the CPU's ([`EightBit`]). Once on the CPU it stays
///   there; the GPU's moves to the CPU's after [`ERRORS_IN_A_ROW`] encode errors in a
///   row, where the CPU's may be used.
/// - Failures in a row, opens and 8-bit encodes, are counted until a picture comes out:
///   from [`ERRORS_IN_A_ROW`] the destinations show that no encoder works.
///
/// An HDR picture never goes to an 8-bit encoder on the GPU ([`Encoding::may_open_on_gpu`],
/// [`Encoding::may_draw_on_gpu`]), nor a picture to an encoder of another transfer
/// ([`Encoding::colours`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Encoding {
    ten_bit: TenBit,
    eight_bit: EightBit,
    /// The encoder open is 10-bit (R.24).
    open_is_hdr: bool,
    /// Opens and 8-bit encodes failed since a picture last came out.
    failures: u32,
    /// Pictures in a row of the other depth than the encoder open.
    other_depth: u32,
    /// Pictures in a row in other colours than the encoder was opened for.
    other_colours: u32,
}

/// What a picture's depth means for the encoder open ([`Encoding::depth`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    Keep,
    /// The picture is left out.
    Drop,
    /// The encoder is opened again, in the picture's depth.
    Reopen,
}

/// The 10-bit path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TenBit {
    /// Used for pictures above 8 bits; `errors`: 10-bit encode errors in a row (the
    /// encoder opened again after each).
    Allowed { errors: u32 },
    /// No 10-bit encoder here, or it kept failing: the HDR output recorded or streamed in
    /// 8 bits, SDR (its 8-bit program is SDR), rather than not at all.
    Failed,
}

/// Where the 8-bit encoder runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EightBit {
    /// None opened yet.
    NotOpened,
    /// A GPU's encoder; `errors`: encode errors in a row (they last across its reopens).
    Gpu { errors: u32 },
    /// The CPU's, kept: a GPU that failed isn't tried again at each new size or rate, nor
    /// swapped in under a running stream.
    Cpu,
}

impl Encoding {
    /// Nothing opened yet: 10 bits allowed, the 8-bit side still to be chosen.
    fn new() -> Self {
        Encoding {
            ten_bit: TenBit::Allowed { errors: 0 },
            eight_bit: EightBit::NotOpened,
            open_is_hdr: false,
            failures: 0,
            other_depth: 0,
            other_colours: 0,
        }
    }

    /// The next picture has 16-bit planes or not (`deep`), on an output that is encoded in
    /// 10 bits when they are there (`ten_bits`). A few without them are left out of a
    /// 10-bit stream; more change it to 8 bits, until a second or so of them came again.
    /// (One such picture made the rest of an HDR recording SDR.)
    fn depth(&mut self, deep: bool, ten_bits: bool) -> Depth {
        let other = if self.open_is_hdr {
            !deep
        } else {
            deep && ten_bits && self.ten_bit_allowed()
        };
        if !other {
            self.other_depth = 0;
            return Depth::Keep;
        }
        self.other_depth += 1;
        let (most, meanwhile) = if self.open_is_hdr {
            (PLAIN_LEFT_OUT, Depth::Drop)
        } else {
            (DEEP_AGAIN - 1, Depth::Keep)
        };
        if self.other_depth <= most {
            return meanwhile;
        }
        self.other_depth = 0;
        Depth::Reopen
    }

    /// The next picture is in the colours the encoder was opened for (`same`), or in others: a
    /// few of those are left out, or, where only their matrix, range or primaries differ
    /// (`same_transfer`), encoded as if they weren't; more open the encoder again, in theirs.
    /// (Never an SDR picture given to a PQ encoder, nor the other way round.)
    fn colours(&mut self, same: bool, same_transfer: bool) -> Depth {
        if same {
            self.other_colours = 0;
            return Depth::Keep;
        }
        self.other_colours += 1;
        if self.other_colours > PLAIN_LEFT_OUT {
            self.other_colours = 0;
            Depth::Reopen
        } else if same_transfer {
            Depth::Keep
        } else {
            Depth::Drop
        }
    }

    /// Whether pictures above 8 bits may still open a 10-bit encoder.
    fn ten_bit_allowed(&self) -> bool {
        matches!(self.ten_bit, TenBit::Allowed { .. })
    }

    /// Whether the encoder in use is 10-bit.
    fn open_is_hdr(&self) -> bool {
        self.open_is_hdr
    }

    /// Whether the 8-bit encoder is the CPU's (kept there).
    fn on_cpu(&self) -> bool {
        self.eight_bit == EightBit::Cpu
    }

    /// Whether an encoder may be opened on the application's GPU for pictures there
    /// (§E.27): never for a 10-bit encoder (`hdr`), never once on the CPU.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    fn may_open_on_gpu(&self, hdr: bool) -> bool {
        !hdr && self.eight_bit != EightBit::Cpu
    }

    /// Whether a picture may be drawn into the encoder on the GPU: never an HDR
    /// picture (`hdr_picture`). In 8 bits it must be tone-mapped first, which only the
    /// read-back path does; drawn on the GPU it went out PQ/HLG-coded, tagged BT.709:
    /// washed out.
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    fn may_draw_on_gpu(hdr_picture: bool) -> bool {
        !hdr_picture
    }

    /// Where an 8-bit encoder may open: on the CPU once there; on the GPU alone for a new
    /// bit rate (`rate_only`: the destinations keep their header); else either.
    fn side(&self, rate_only: bool) -> crate::Side {
        match (self.eight_bit, rate_only) {
            (EightBit::Cpu, _) => crate::Side::Cpu,
            (_, true) => crate::Side::Gpu,
            _ => crate::Side::Any,
        }
    }

    /// An encoder opened: a 10-bit one (`hdr`: the 8-bit side unchanged), else an 8-bit
    /// one on the CPU (`cpu`) or a GPU (keeping that GPU's errors in a row). That it works
    /// only a picture out of it shows ([`picture_out`](Self::picture_out)).
    fn opened(&mut self, hdr: bool, cpu: bool) {
        if !hdr {
            self.eight_bit = match (cpu, self.eight_bit) {
                (true, _) => EightBit::Cpu,
                (false, EightBit::Gpu { errors }) => EightBit::Gpu { errors },
                (false, _) => EightBit::Gpu { errors: 0 },
            };
        }
    }

    /// The encoder just opened (10-bit: `hdr`) is the one in use now.
    fn installed(&mut self, hdr: bool) {
        self.open_is_hdr = hdr;
    }

    /// An encoder failed to open (not a new bit rate's, not a 10-bit one) or failed on a
    /// picture in 8 bits. Returns whether that makes [`ERRORS_IN_A_ROW`] or more with no
    /// picture out since (the destinations shown as retrying).
    fn failed(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.failures >= ERRORS_IN_A_ROW
    }

    /// A picture came out of the encoder. Returns whether it had failed before (the
    /// destinations to be told that it works again).
    fn picture_out(&mut self) -> bool {
        std::mem::take(&mut self.failures) > 0
    }

    /// A 10-bit encoder failed to open: 8 bits, SDR, from now.
    fn ten_bit_open_failed(&mut self) {
        self.ten_bit = TenBit::Failed;
    }

    /// A picture went to the 10-bit encoder. Only packets out (`packets`) show that it
    /// works and clear its errors: a fresh one holds the first pictures, and failing
    /// after them it opened again for ever.
    fn ten_bit_encoded(&mut self, packets: bool) {
        if packets && self.ten_bit_allowed() {
            self.ten_bit = TenBit::Allowed { errors: 0 };
        }
    }

    /// A 10-bit encode failed (the encoder is opened again). Returns whether that made
    /// [`ERRORS_IN_A_ROW`] in a row: 8 bits, SDR, from now.
    fn ten_bit_encode_failed(&mut self) -> bool {
        let TenBit::Allowed { errors } = self.ten_bit else {
            return true;
        };
        let errors = errors + 1;
        if errors >= ERRORS_IN_A_ROW {
            self.ten_bit = TenBit::Failed;
            true
        } else {
            self.ten_bit = TenBit::Allowed { errors };
            false
        }
    }

    /// A picture went to the 8-bit encoder: a GPU's errors in a row are cleared once
    /// packets come out (`packets`; as for 10 bits).
    fn eight_bit_encoded(&mut self, packets: bool) {
        if packets && let EightBit::Gpu { .. } = self.eight_bit {
            self.eight_bit = EightBit::Gpu { errors: 0 };
        }
    }

    /// An 8-bit encode failed (the encoder is opened again). A GPU's encoder that opens
    /// but fails on every picture (a size its driver won't take) gives way to the CPU's
    /// after [`ERRORS_IN_A_ROW`] in a row where `cpu_fallback` allows it, rather than being
    /// opened again for each picture. Returns whether it moved to the CPU.
    fn eight_bit_encode_failed(&mut self, cpu_fallback: bool) -> bool {
        let EightBit::Gpu { errors } = self.eight_bit else {
            return false;
        };
        let errors = errors.saturating_add(1);
        if errors >= ERRORS_IN_A_ROW && cpu_fallback {
            self.eight_bit = EightBit::Cpu;
            // (The CPU's encoder has its own tries.)
            self.failures = 0;
            true
        } else {
            self.eight_bit = EightBit::Gpu { errors };
            false
        }
    }
}

impl EncodeState {
    fn new(tracks: usize) -> Self {
        EncodeState {
            idle_since: None,
            pending_pts: VecDeque::new(),
            version: 0,
            easing: Easing::new(Instant::now()),
            sound_rate: None,
            to_48k: crate::opus_feed::To48k::default(),
            numbered_48k: numbered::To48k::default(),
            numbers: numbered::Numbers::default(),
            numbers_said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
            moves_said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
            left_out: false,
            picture_since: false,
            sound_end: None,
            realign: true,
            last_audio: None,
            last_vpts: -1,
            t0: None,
            last_picture_ts: None,
            latest: None,
            sound_ts: None,
            sound_to: None,
            scaled16: None,
            scaler16: None,
            scaled: None,
            scaler: None,
            #[cfg(feature = "gpu")]
            down: Default::default(),
            #[cfg(feature = "gpu")]
            rounder: Default::default(),
            tracks,
            extra: Vec::new(),
            aenc: None,
            aac_said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
            headers: None,
            enc: Encoding::new(),
            colour: None,
            retry_at: None,
            venc: None,
        }
    }

    /// The encoder open makes 10-bit video of SDR pictures: 8-bit ones are the same pictures
    /// to it.
    fn ten_bit_sdr(&self) -> bool {
        self.enc.open_is_hdr() && self.colour.is_some_and(|c| c.transfer == Transfer::Sdr)
    }

    /// The output's time origin (100 ns) for `f`: the first frame's stamp, moved when the
    /// pictures' stamps step back by over [`STEP_BACK`] (the site clock came or went, the
    /// system clock was set back) so that the output's time carries on a picture after
    /// the last. Kept, the next pictures were squeezed into a few ms and the sound
    /// dropped until the old time was passed again. Sound alone moves
    /// nothing: it may come well behind the pictures (a writer holding it back).
    ///
    /// A step forward by over [`STEP_FORWARD`] (pictures or sound):
    /// - what the stamps moved on beyond the time that passed here (`now`, a clock nobody
    ///   sets) is a jump of the clock, and is taken out: it left a hole of its length in
    ///   the recording, and players of a stream stalled;
    /// - with `cut_stops`, where the output's sound was coming until then, the whole step
    ///   is taken out (the output stopped and came back): time carries on a picture after
    ///   the last. Not where no sound was coming: an output may send a still picture only
    ///   when it changes, and its pauses are the programme.
    ///
    /// A step that the sound goes across is neither: the pictures stood still, and what was
    /// heard meanwhile came in one long block, stamped from its start. (Taken out of the
    /// pictures' time, all later sound was late by its length.)
    ///
    /// Each cut is logged with its length, and the sound lined up afresh.
    fn origin(&mut self, f: &TappedFrame, cut_stops: bool, now: Instant) -> i64 {
        let mut t0 = *self.t0.get_or_insert(f.timestamp);
        let ts = f.timestamp;
        let period = if f.frame_rate.0 == 0 {
            0
        } else {
            10_000_000 * f.frame_rate.1.max(1) as i64 / f.frame_rate.0 as i64
        };
        // (The end of a frame's sound lies about a picture on from its stamp, less what the
        // sound is stamped early by.)
        let across = self
            .sound_to
            .is_some_and(|to| ts <= to.saturating_add(STEP_FORWARD / 2));
        match self.latest {
            Some((last, at)) if ts > last + STEP_FORWARD && !across => {
                let step = ts - last;
                let real = i64::try_from(now.saturating_duration_since(at).as_nanos() / 100)
                    .unwrap_or(i64::MAX);
                let stopped = cut_stops && self.sound_ts.is_some_and(|s| last - s < STEP_FORWARD);
                let keep = if stopped {
                    period
                } else if step - real > STEP_FORWARD {
                    real.max(period)
                } else {
                    step
                };
                if keep < step {
                    t0 += step - keep;
                    self.t0 = Some(t0);
                    self.realign = true;
                    log(&format!(
                        "gateway: {:.1} s taken out of the time line ({})",
                        (step - keep) as f64 / 1e7,
                        if stopped {
                            "the output stopped and came back"
                        } else {
                            "the clock jumped forward"
                        }
                    ));
                }
                self.latest = Some((ts, now));
            }
            Some((last, _)) if ts < last => {}
            _ => self.latest = Some((ts, now)),
        }
        if !f.audio.is_empty() {
            self.sound_ts = Some(self.sound_ts.map_or(ts, |s| s.max(ts)));
            let n = f.audio.first().map_or(0, |c| c.len()) as i64;
            let to = ts + n * 10_000_000 / i64::from(f.sample_rate.max(1));
            self.sound_to = Some(self.sound_to.map_or(to, |s| s.max(to)));
        }
        if f.planes.is_empty() {
            return t0;
        }
        let latest = match self.last_picture_ts {
            Some(last) if ts < last - STEP_BACK => {
                t0 -= last - ts + period;
                self.t0 = Some(t0);
                // The new clock's stamps from here.
                self.latest = Some((ts, now));
                self.sound_ts = None;
                self.sound_to = None;
                ts
            }
            Some(last) => last.max(ts),
            None => ts,
        };
        self.last_picture_ts = Some(latest);
        t0
    }

    /// The sound's clock went elsewhere, and no picture came to say so
    /// ([`origin`](Self::origin) goes by the pictures): the origin `t0` moved so that what
    /// is stamped now lies `by` samples at `rate` later in the output, and every stamp
    /// remembered with it, so that the next picture of the new clock moves nothing again.
    fn move_origin(&mut self, t0: i64, by: i64, rate: u32) -> i64 {
        let by = (i128::from(by) * 10_000_000 / i128::from(rate.max(1))) as i64;
        let t0 = t0 - by;
        self.t0 = Some(t0);
        for stamp in [
            &mut self.last_picture_ts,
            &mut self.sound_ts,
            &mut self.sound_to,
        ] {
            *stamp = stamp.map(|s| s - by);
        }
        self.latest = self.latest.map(|(s, at)| (s - by, at));
        t0
    }

    /// The first sound (and after silence) exactly where its timestamp puts it; then the
    /// sample count is the clock, the timestamps only catching a restart or a gap (over
    /// 100 ms adrift), never jitter, and a step that lasts (over 2 ms on average for a
    /// second: a source that started over, its sound moved against its pictures; at 5 ms
    /// a restart's step of 3-4 ms stayed in the recording): up to 50 ms (the program's sound
    /// buffer settling, a few ms to a block: lined up at once it was a dip of that length in
    /// the recording) it is eased out ([`Easing`]), more is lined up. Returns whether the
    /// sound was lined up afresh, and the samples to skip at the block's start.
    fn line_up_sound(&mut self, pts: i64, rate: u32) -> (bool, usize) {
        let a = self.aenc.as_mut().unwrap();
        let now = Instant::now();
        let ahead = a.drift(pts);
        if !a.synced() || ahead.abs() > rate as i64 / 10 {
            // (Its clock is set by this block, below.)
            self.easing.clear(now);
        } else if self.easing.look(ahead, rate, now) {
            self.realign = true;
        }
        let realigned = std::mem::take(&mut self.realign);
        let skip = if realigned {
            self.easing.clear(now);
            a.align(pts)
        } else {
            a.sync_to(pts, rate as i64 / 10);
            0
        };
        (realigned, skip)
    }
}

/// An HDR picture's 8-bit planes (PQ or HLG, BT.2020; `width` × `height` in `layout`) as
/// SDR BT.709 planes: tone-mapped as the library does for SDR screens (BT.2408's 203
/// nits as white).
fn hdr_to_sdr(
    planes: &[idn_open_protocol::shq::Plane],
    width: usize,
    height: usize,
    layout: idn_open_protocol::shq::Fourcc,
    t: idn_open_protocol::color::Transfer,
) -> Vec<idn_open_protocol::shq::Plane> {
    use idn_open_protocol::color::{self, AlphaMode, ColorConfig, Matrix, Primaries};
    let hdr = ColorConfig {
        matrix: Matrix::Bt2020,
        transfer: t,
        primaries: Primaries::Bt2020,
        sdr_white_nits: 203.0,
        ..ColorConfig::default()
    };
    let rgba = color::planes_to_rgba(planes, width, height, AlphaMode::Opaque, &hdr);
    color::rgba_to_planes(
        &rgba,
        width,
        height,
        width * 4,
        layout,
        AlphaMode::Opaque,
        &ColorConfig::default(),
    )
}

#[cfg(test)]
mod tests;
