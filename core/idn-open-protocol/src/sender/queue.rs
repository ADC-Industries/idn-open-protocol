//! Frames on their way to a receiver: its queue (the newest picture wins), and its use of
//! this machine's rings (§E.26).

use super::*;

impl MachineRing {
    /// The control page, made on first need.
    pub(super) fn control(&mut self) -> Option<Arc<crate::machine::Control>> {
        if self.control.is_none() {
            self.control = Some(Arc::new(crate::machine::Control::create().ok()?));
            self.generation += 1;
        }
        self.control.clone()
    }
}

impl<'a> RingUse<'a> {
    pub(super) fn new(machine: &'a MachineRings, precise: bool) -> Self {
        {
            let mut m = machine.rings.lock_ok();
            m.users += 1;
            m.precise_users += usize::from(precise);
        }
        machine.live.store(true, Ordering::Relaxed);
        RingUse { machine, precise }
    }
}

impl Drop for RingUse<'_> {
    fn drop(&mut self) {
        let mut m = self.machine.rings.lock_ok();
        m.users = m.users.saturating_sub(1);
        m.precise_users = m.precise_users.saturating_sub(usize::from(self.precise));
        if m.users == 0 {
            // Freed; the generation keeps counting, so a new set is offered as new.
            let generation = m.generation + 1;
            *m = MachineRing {
                generation,
                ..Default::default()
            };
            self.machine.live.store(false, Ordering::Relaxed);
            self.machine.numbers.lock_ok().1.clear();
        }
    }
}

impl<'a> Take<'a> {
    pub(super) fn new(machine: &'a MachineRings, gpu: bool) -> Self {
        let mut m = machine.rings.lock_ok();
        if gpu {
            m.gpu_takers += 1;
        } else {
            m.cpu_takers += 1;
        }
        Take { machine, gpu }
    }
}

impl Drop for Take<'_> {
    fn drop(&mut self) {
        let mut m = self.machine.rings.lock_ok();
        if self.gpu {
            m.gpu_takers = m.gpu_takers.saturating_sub(1);
        } else {
            m.cpu_takers = m.cpu_takers.saturating_sub(1);
        }
    }
}

impl InRing {
    pub(super) fn there(self) -> bool {
        self != InRing::No
    }
}

/// `f` without its picture (its audio, if any, to keep).
pub(crate) fn audio_part(old: &MediaFrame) -> Option<Arc<MediaFrame>> {
    (!old.audio.is_empty() || old.hx_audio.is_some()).then(|| {
        Arc::new(MediaFrame {
            fourcc: old.fourcc,
            frame_rate: old.frame_rate,
            audio: old.audio.clone(),
            sample_rate: old.sample_rate,
            timecode: old.timecode,
            timestamp: old.timestamp,
            account: old.account,
            hx_audio: old.hx_audio.clone(),
            ..Default::default()
        })
    })
}

/// What a receiver's queue dropped to make room: pictures and blocks of sound apart (a
/// skipped picture lowers the receiver's quality, lost sound doesn't).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Dropped {
    pub(super) pictures: u64,
    pub(super) sounds: u64,
}

impl Dropped {
    /// Counts `f`, dropped whole.
    fn count(&mut self, f: &MediaFrame) {
        self.pictures += u64::from(f.width > 0 || f.hx_video.is_some());
        self.sounds += u64::from(!f.audio.is_empty() || f.hx_audio.is_some());
    }
}

/// How long `f`'s sound plays (at least 100 µs where it has any); zero without sound.
pub(super) fn sound_len(f: &MediaFrame) -> Duration {
    let samples = match &f.hx_audio {
        Some((_, samples, _)) => u64::from(*samples),
        None => f.audio.first().map_or(0, |c| c.len() as u64),
    };
    if f.audio.is_empty() && f.hx_audio.is_none() {
        return Duration::ZERO;
    }
    Duration::from_micros(samples * 1_000_000 / u64::from(f.sample_rate.max(1)))
        .max(Duration::from_micros(100))
}

impl QuicQueue {
    /// Pictures waiting for the driver, at most: more only make them late (the driver
    /// skips those it sees too late).
    pub(super) const PICTURES: usize = 8;
    /// Sound waiting for the driver, at most: a driver held up for less loses none. Sound
    /// older than this is too late for a live receiver.
    pub(super) const SOUND: Duration = Duration::from_millis(500);

    /// The queue, and the end the driver takes frames from ([`QuicWaiting::taken`] for
    /// each).
    pub(super) fn new() -> (QuicQueue, std::sync::mpsc::Receiver<QuicFrame>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = Arc::default();
        (QuicQueue { tx, waiting }, rx)
    }

    /// Queues `f`, without its picture or its sound where there is no room for it. Gives
    /// whether the picture and the sound were taken (true too where it has none).
    /// Called from one thread, the receiver's session.
    pub(super) fn send(&self, mut f: QuicFrame) -> (bool, bool) {
        let w = &self.waiting;
        let picture = f.msgs.iter().any(|m| m.0);
        let sound = f.msgs.iter().any(|m| !m.0);
        let picture_goes = !picture || w.pictures.load(Ordering::Relaxed) < Self::PICTURES;
        let waits = Duration::from_micros(w.sound_us.load(Ordering::Relaxed));
        // (A block longer than the bound goes when nothing waits.)
        let sound_goes = !sound || waits.is_zero() || waits + f.sound <= Self::SOUND;
        if !picture_goes {
            f.msgs.retain(|m| !m.0);
            (f.hx_key, f.regions_whole) = (None, None);
        }
        if !sound_goes {
            f.msgs.retain(|m| m.0);
        }
        if !sound || !sound_goes {
            f.sound = Duration::ZERO;
        }
        if f.msgs.is_empty() {
            return (picture_goes, sound_goes);
        }
        if picture && picture_goes {
            w.pictures.fetch_add(1, Ordering::Relaxed);
        }
        w.sound_us
            .fetch_add(f.sound.as_micros() as u64, Ordering::Relaxed);
        if self.tx.send(f).is_err() {
            // (The driver has ended: the session ends at its next frame.)
            return (!picture, !sound);
        }
        (picture_goes, sound_goes)
    }
}

impl QuicWaiting {
    /// The driver took `f` out of the queue.
    pub(super) fn taken(&self, f: &QuicFrame) {
        if f.msgs.iter().any(|m| m.0) {
            self.pictures.fetch_sub(1, Ordering::Relaxed);
        }
        self.sound_us
            .fetch_sub(f.sound.as_micros() as u64, Ordering::Relaxed);
    }
}

impl FrameQueue {
    const VIDEO: usize = 2;
    /// HX pictures, at most; with this many frames of any kind the receiver counts as far
    /// behind.
    pub(super) const MAX: usize = 64;
    /// Sound on its own, at most, by the time it plays: a session held up for less loses
    /// none (counted in frames, 64 blocks of 32 samples were 43 ms).
    pub(super) const SOUND: Duration = QuicQueue::SOUND;
    /// The most blocks of sound that can wait: [`SOUND`](Self::SOUND) of the shortest
    /// [`sound_len`] gives.
    pub(super) const SOUND_BLOCKS: usize = 5000;

    fn is_video(f: &MediaFrame) -> bool {
        !f.planes.is_empty() && f.hx_video.is_none()
    }

    fn has_picture(f: &MediaFrame) -> bool {
        f.width > 0 || !f.planes.is_empty() || f.hx_video.is_some()
    }

    /// How long `f` plays, a block of sound without a picture; zero for any other frame.
    fn sound_alone(f: &MediaFrame) -> Duration {
        if Self::has_picture(f) {
            Duration::ZERO
        } else {
            sound_len(f)
        }
    }

    /// Queues `f`; returns what was dropped to make room, or `None` once the receiver's
    /// thread has ended.
    pub(super) fn push(&self, f: Arc<MediaFrame>) -> Option<Dropped> {
        self.push_keeping(f, &|_, _| {})
    }

    /// As [`push`](Self::push), telling `kept(frame, sound)` of each frame whose picture
    /// was dropped and whose sound stays as `sound`.
    pub(super) fn push_keeping(
        &self,
        mut f: Arc<MediaFrame>,
        kept: &dyn Fn(&Arc<MediaFrame>, &Arc<MediaFrame>),
    ) -> Option<Dropped> {
        let mut g = self.q.lock_ok();
        let (q, closed, hx_need_key) = &mut *g;
        if *closed {
            return None;
        }
        let mut dropped = Dropped::default();
        if Self::is_video(&f) && q.iter().filter(|m| Self::is_video(m)).count() >= Self::VIDEO {
            let i = q.iter().position(|m| Self::is_video(m)).unwrap();
            let old = q.remove(i).unwrap();
            dropped.pictures += 1;
            // Keep the audio that came with the picture.
            if let Some(a) = audio_part(&old) {
                kept(&old, &a);
                q.insert(i, a);
            }
        }
        if q.len() >= Self::MAX
            && let Some(first) = q.iter().position(|m| m.hx_video.is_some())
        {
            // Too far behind on HX: drop the pictures before the newest queued
            // keyframe (the stream restarts there). Without one after the first picture
            // there is nothing to drop but all of them, once as many as may wait do: then
            // the next keyframe restarts. (A keyframe at the very front frees nothing: the
            // full queue would lose it and send its pictures without it, a broken picture
            // until the next keyframe.)
            let key_at = q
                .iter()
                .rposition(|m| m.hx_video.as_ref().is_some_and(|h| h.1))
                .filter(|&i| i > first);
            let hx = q.iter().filter(|m| m.hx_video.is_some()).count();
            if key_at.is_some() || hx >= Self::MAX {
                let rest = q.split_off(key_at.unwrap_or(q.len()));
                dropped.pictures += q.iter().filter(|m| m.hx_video.is_some()).count() as u64;
                *q = q
                    .drain(..)
                    .filter_map(|m| {
                        if m.hx_video.is_some() {
                            audio_part(&m).inspect(|a| kept(&m, a))
                        } else {
                            Some(m)
                        }
                    })
                    .chain(rest)
                    .collect();
                *hx_need_key = key_at.is_none();
            }
        }
        if let Some((_, key, _)) = &f.hx_video {
            if *key {
                *hx_need_key = false;
            } else if *hx_need_key {
                dropped.pictures += 1;
                match audio_part(&f) {
                    Some(a) => {
                        kept(&f, &a);
                        f = a;
                    }
                    None => return Some(dropped),
                }
            }
        }
        if q.len() >= Self::MAX {
            // Behind by many blocks of sound: a picture waiting among them, without sound
            // of its own, goes before any of them does.
            let picture =
                |m: &MediaFrame| Self::is_video(m) && m.audio.is_empty() && m.hx_audio.is_none();
            // Frames that are neither (a message on its own) are bounded by their number.
            let neither = |m: &MediaFrame| !Self::has_picture(m) && sound_len(m).is_zero();
            let i = q.iter().position(|m| picture(m)).or_else(|| {
                (q.iter().filter(|m| neither(m)).count() >= Self::MAX)
                    .then(|| q.iter().position(|m| neither(m)))
                    .flatten()
            });
            if let Some(old) = i.and_then(|i| q.remove(i)) {
                dropped.count(&old);
            }
        }
        // Sound on its own has room by its time, whatever the length of its blocks: the
        // oldest goes past that. (A block longer than the bound goes in when no other
        // waits.)
        let own = Self::sound_alone(&f);
        let mut waits: Duration = q.iter().map(|m| Self::sound_alone(m)).sum();
        while !waits.is_zero() && waits + own > Self::SOUND {
            let Some(old) = q
                .iter()
                .position(|m| !Self::sound_alone(m).is_zero())
                .and_then(|i| q.remove(i))
            else {
                break;
            };
            waits = waits.saturating_sub(Self::sound_alone(&old));
            dropped.count(&old);
        }
        q.push_back(f);
        self.ready.notify_one();
        Some(dropped)
    }

    /// The receiving side is gone: nothing pushed here is ever taken.
    pub(super) fn is_closed(&self) -> bool {
        self.q.lock_ok().1
    }

    /// Whether its HX waits for a keyframe (cut for being far behind).
    pub(super) fn needs_key(&self) -> bool {
        self.q.lock_ok().2
    }

    /// Closed from the sending side (its encoder stopped): the receiver's session ends, and
    /// the receiver connects again.
    pub(super) fn close(&self) {
        let mut g = self.q.lock_ok();
        g.1 = true;
        g.0.clear();
        self.ready.notify_all();
    }

    /// Empties the queue: of `f` and what waited behind it, the newest with a picture (a
    /// source that holds still may not send another soon), or the newest if none has one;
    /// and whether HX was dropped, so that its stream must start again on a keyframe.
    pub(super) fn newest(&self, mut f: Arc<MediaFrame>) -> (Arc<MediaFrame>, bool) {
        let picture = |f: &MediaFrame| !f.planes.is_empty() || f.hx_video.is_some();
        let mut dropped_hx = false;
        while let Some(n) = self.recv_timeout(Duration::ZERO) {
            if picture(&n) || !picture(&f) {
                dropped_hx |= f.hx_video.is_some();
                f = n;
            }
        }
        (f, dropped_hx)
    }

    pub(super) fn recv_timeout(&self, t: Duration) -> Option<Arc<MediaFrame>> {
        let mut g = self.q.lock_ok();
        let end = Instant::now() + t;
        loop {
            if let Some(f) = g.0.pop_front() {
                return Some(f);
            }
            let left = end.checked_duration_since(Instant::now())?;
            g = self
                .ready
                .wait_timeout(g, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for FrameRx {
    fn drop(&mut self) {
        let mut g = self.0.q.lock_ok();
        g.1 = true;
        g.0.clear();
    }
}
