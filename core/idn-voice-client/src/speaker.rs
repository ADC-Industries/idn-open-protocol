//! The speaker's side, on the sound engine's parts (idn_voice_audio::timed): one talker per
//! (kind, talker, channel), each packet decoded on the thread that brings it, each talker
//! played at a delay of its own (by a handset's rules: `TalkSettings::handset`), mixed into
//! 48 kHz mono, each channel at its own volume. Pulled by the app's audio thread, which only
//! plays.
//!
//! Packets are decoded at their own length (10 or 20 ms, read from each packet: a site's
//! talkers may send either). A backlog (a resume's, a stall's) is caught up on: silence
//! skipped, and with much of it two packets played as one.

use crate::LockOk as _;
use crate::SPEAKER_RATE;
use idn_voice_audio::Decoder;
use idn_voice_audio::jitter::Counters;
use idn_voice_audio::timed::out::{self, SpeakerSettings};
use idn_voice_audio::timed::{TalkIn, TalkOut, TalkSettings, talk};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// A talker not heard for this long is let go, its decoder with it.
const FORGET: Duration = Duration::from_secs(30);
/// Talkers played at most; past it the one quiet longest is let go.
const MAX_TALKERS: usize = 32;
/// The shortest and the longest wait between two looks at the talkers. (The delay played
/// moves meanwhile, and with it the time a packet must be there.)
const WAIT: (Duration, Duration) = (Duration::from_micros(500), Duration::from_millis(10));

/// The site's jitter settings until it says its own.
const FIRST_LIMITS: Limits = (200, 2000);

/// The wait for a look wanted in `ns`.
fn until(ns: i64) -> Duration {
    Duration::from_nanos(ns.max(0) as u64).clamp(WAIT.0, WAIT.1)
}

/// One stream's key: kind, talker, channel.
pub(crate) type Key = (u8, u32, u32);

/// Jitter settings, ms: (start, max).
pub(crate) type Limits = (u32, u32);

/// What the speaker reports.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpeakerStats {
    pub streams: usize,
    pub packets: u64,
    /// The longest delay of a talker, ms: as it is played, and as it is wanted.
    pub buffered_ms: u32,
    pub target_ms: u32,
    pub lost: u64,
    pub stalls: u64,
    pub late: u64,
    pub duplicates: u64,
    pub dropped: u64,
    /// Talkers whose packets come later, again and again, than the most their channel
    /// allows for (its longest jitter setting).
    pub at_most: usize,
}

/// What the audio thread takes its sound from, behind a lock.
pub(crate) trait Play {
    /// Fills `out` with the mix; the app's output holds it for `held_ns` before it is
    /// heard (0: not known).
    fn pull(&mut self, out: &mut [f32], held_ns: i64);
    /// The app was given `samples` meanwhile that did not come from here.
    fn passed(&mut self, samples: u64);
}

/// How long the app's audio thread looks again for a speaker held by another thread, which
/// holds it for a few µs unless it is set aside: no longer.
const LOOK: Duration = Duration::from_micros(100);
/// The fade to silence while the speaker can't be had, and back: 2.5 ms, in samples.
const HELD_FADE: u32 = 120;

/// The app's audio thread's side of the speaker, which never waits for the lock. While
/// another thread holds it (one set aside by a busy machine), the last sample fades to
/// silence; the sound then goes on where it would be by now, faded in. (Written by the audio
/// thread alone: atomics, to be shared.)
#[derive(Default)]
pub(crate) struct Ear {
    /// The last sample from the speaker, as bits.
    last: AtomicU32,
    /// How far the fade is down: 0 the sound in full, [`HELD_FADE`] silence.
    down: AtomicU32,
    /// Pulls that found the speaker held.
    held: AtomicU64,
    /// Samples given out of the fade alone since the speaker was last had.
    alone: AtomicU64,
}

impl Ear {
    /// Fills `out` from `speaker`, at once; the app's output holds it for `held_ns`.
    pub fn pull<P: Play>(&self, speaker: &Mutex<P>, out: &mut [f32], held_ns: i64) {
        let share = |down: u32| 1.0 - down as f32 / HELD_FADE as f32;
        let mut down = self.down.load(Ordering::Relaxed);
        let mut got = speaker.try_lock_ok();
        if got.is_none() {
            let from = Instant::now();
            while got.is_none() && from.elapsed() < LOOK {
                std::hint::spin_loop();
                got = speaker.try_lock_ok();
            }
        }
        if let Some(mut sp) = got {
            sp.passed(self.alone.swap(0, Ordering::Relaxed));
            sp.pull(out, held_ns);
            drop(sp);
            if let Some(v) = out.last() {
                self.last.store(v.to_bits(), Ordering::Relaxed);
            }
            for v in out.iter_mut() {
                if down == 0 {
                    break;
                }
                down -= 1;
                *v *= share(down);
            }
        } else {
            self.held.fetch_add(1, Ordering::Relaxed);
            self.alone.fetch_add(out.len() as u64, Ordering::Relaxed);
            let last = f32::from_bits(self.last.load(Ordering::Relaxed));
            for v in out.iter_mut() {
                down = (down + 1).min(HELD_FADE);
                *v = last * share(down);
            }
        }
        self.down.store(down, Ordering::Relaxed);
    }

    /// Pulls so far that found the speaker held.
    pub fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }
}

struct Talk {
    into: TalkIn<Decoder>,
    last: Instant,
}

/// The network's side.
struct Talks {
    talks: HashMap<Key, Talk>,
    site: Limits,
    channels: HashMap<u32, Limits>,
    volumes: HashMap<u32, f32>,
    /// Counters of talkers let go.
    gone: Counters,
    /// A task looks after what is missing and what waits; when it looks next.
    ticking: bool,
    look_at: i128,
}

/// The audio thread's side.
pub(crate) struct Playing {
    started: Instant,
    /// The app's output ran empty ([`Speaker::card_fault`]).
    fault: Arc<AtomicBool>,
    speaker: out::Speaker<Key>,
}

impl Play for Playing {
    fn pull(&mut self, out: &mut [f32], held_ns: i64) {
        let now = self.started.elapsed().as_nanos() as i128;
        if self.fault.swap(false, Ordering::Relaxed) {
            self.speaker.card_fault();
        }
        self.speaker.pull(&mut [out], now, held_ns);
    }

    fn passed(&mut self, samples: u64) {
        self.speaker.passed(samples);
    }
}

/// The speaker: the network's side and the audio thread's, each with its own lock. The
/// second is only ever held for a moment, and nothing is decoded, made or freed under it.
pub(crate) struct Speaker {
    /// What time is counted from, on both sides.
    started: Instant,
    talks: Mutex<Talks>,
    /// Wakes the task that looks after them.
    wake: Arc<Notify>,
    /// Told to the audio thread's side without its lock.
    fault: Arc<AtomicBool>,
    pub playing: Mutex<Playing>,
}

impl Speaker {
    pub fn new() -> Speaker {
        let started = Instant::now();
        let settings = SpeakerSettings {
            talkers: MAX_TALKERS,
            ..SpeakerSettings::default()
        };
        let fault = Arc::<AtomicBool>::default();
        Speaker {
            started,
            wake: Arc::default(),
            fault: fault.clone(),
            talks: Mutex::new(Talks {
                talks: HashMap::new(),
                site: FIRST_LIMITS,
                channels: HashMap::new(),
                volumes: HashMap::new(),
                gone: Counters::default(),
                ticking: false,
                look_at: 0,
            }),
            playing: Mutex::new(Playing {
                started,
                fault,
                speaker: out::Speaker::new(1, SPEAKER_RATE, settings),
            }),
        }
    }

    /// The app's output ran empty: the talkers go back to their delays at the next pull.
    /// Never waits.
    pub fn card_fault(&self) {
        self.fault.store(true, Ordering::Relaxed);
    }

    /// The time since the start, ns.
    fn now(&self) -> i128 {
        self.started.elapsed().as_nanos() as i128
    }

    /// A packet from the server.
    pub fn put(self: &Arc<Self>, key: Key, seq: u32, packet: Vec<u8>) {
        let now = self.now();
        let mut talks = self.talks.lock_ok();
        self.forget(&mut talks, &key);
        if !talks.talks.contains_key(&key) && !self.add(&mut talks, key) {
            return;
        }
        let Some(t) = talks.talks.get_mut(&key) else {
            return;
        };
        t.last = Instant::now();
        t.into.arrived(seq, packet, now);
        // What is missing is made up at its time, and what a dead link held is decoded as
        // its time comes, also if the talker says no more.
        let Some(look) = t.into.next_look(now) else {
            return;
        };
        let at = now + i128::from(look);
        if talks.ticking {
            if at < talks.look_at {
                talks.look_at = at;
                self.wake.notify_one();
            }
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            talks.ticking = true;
            talks.look_at = at;
            let (this, wake) = (Arc::downgrade(self), self.wake.clone());
            let mut wait = until(look);
            runtime.spawn(async move {
                loop {
                    // (Woken: something is wanted sooner.)
                    let _ = tokio::time::timeout(wait, wake.notified()).await;
                    let Some(next) = this.upgrade().and_then(|t| t.tick()) else {
                        return;
                    };
                    wait = next;
                }
            });
        }
    }

    /// Makes up what is missing by now and decodes what is near its time: how long until the
    /// next look, if there is anything to look after.
    fn tick(&self) -> Option<Duration> {
        let mut talks = self.talks.lock_ok();
        let now = self.now();
        let mut next: Option<i64> = None;
        for t in talks.talks.values_mut() {
            if t.into.next_look(now) == Some(0) {
                t.into.tick(now);
            }
            if let Some(look) = t.into.next_look(now) {
                next = Some(next.map_or(look, |n| n.min(look)));
            }
        }
        talks.ticking = next.is_some();
        let wait = until(next?);
        talks.look_at = now + wait.as_nanos() as i128;
        Some(wait)
    }

    /// Makes a talker for `key`: whether it could.
    fn add(&self, talks: &mut Talks, key: Key) -> bool {
        // (An IEM channel's stream is stereo, mixed down.)
        let Ok(decoder) = Decoder::new(key.0 == 3) else {
            return false;
        };
        let settings = TalkSettings::handset(talks.limits(key.2));
        let Some((mut into, out)) = talk(decoder, 1, SPEAKER_RATE, settings) else {
            return false;
        };
        let gain = talks.volumes.get(&key.2).copied().unwrap_or(1.0);
        let over = {
            let mut playing = self.playing.lock_ok();
            into.excused_by(playing.speaker.still());
            playing.speaker.add(key, out, gain)
        };
        if over.is_some() {
            return false;
        }
        let last = Instant::now();
        talks.talks.insert(key, Talk { into, last });
        true
    }

    /// Lets go of the talkers not heard for long, and of the quietest if there is no room
    /// for `key`.
    fn forget(&self, talks: &mut Talks, key: &Key) {
        let full = talks.talks.len() >= MAX_TALKERS && !talks.talks.contains_key(key);
        let quietest = talks.talks.iter().min_by_key(|(_, t)| t.last);
        let Some((old, last)) = quietest.map(|(k, t)| (*k, t.last)) else {
            return;
        };
        if old == *key || !(full || last.elapsed() > FORGET) {
            return;
        }
        // (One a packet. Freed here, with the audio thread's lock let go.)
        let gone: Option<TalkOut> = self.playing.lock_ok().speaker.remove(old);
        drop(gone);
        if let Some(t) = talks.talks.remove(&old) {
            talks.gone.add(t.into.counters());
        }
    }

    /// The site's jitter settings.
    pub fn site_limits(&self) -> Limits {
        self.talks.lock_ok().site
    }

    /// The site's jitter settings and each channel's (from `hello` and `channels`).
    pub fn set_limits(&self, site: Limits, channels: HashMap<u32, Limits>) {
        let now = self.now();
        let mut talks = self.talks.lock_ok();
        talks.channels = channels;
        talks.set_site(site, now);
    }

    /// The site's jitter settings alone (a `settings` or `link` message's `link` block):
    /// each channel's own kept, every talker playing now set again.
    pub fn set_site_limits(&self, site: Limits) {
        let now = self.now();
        self.talks.lock_ok().set_site(site, now);
    }

    pub fn set_volume(&self, channel: u32, gain: f32) {
        // (A NaN would silence the whole mix through the sum.)
        if !gain.is_finite() {
            return;
        }
        let gain = gain.clamp(0.0, 4.0);
        let mut talks = self.talks.lock_ok();
        talks.volumes.insert(channel, gain);
        self.playing
            .lock_ok()
            .speaker
            .set_gain(gain, |key| key.2 == channel);
    }

    /// A replay ended: its stream's next packets may count from 0 again.
    pub fn replay_ended(&self) {
        for (key, t) in &mut self.talks.lock_ok().talks {
            if key.0 == 2 {
                t.into.end();
            }
        }
    }

    /// The counts, and as `target_ms` and `buffered_ms` the longest delay of a talker as
    /// it is wanted and as it is played.
    pub fn stats(&self) -> SpeakerStats {
        let talks = self.talks.lock_ok();
        let mut all = talks.gone;
        for t in talks.talks.values() {
            all.add(t.into.counters());
        }
        let ms = |ns: i64| (ns.max(0) / 1_000_000) as u32;
        let (target_ms, buffered_ms) = self
            .playing
            .lock_ok()
            .speaker
            .delays()
            .map(|(_, wanted, played)| (ms(wanted.total_ns()), ms(played)))
            .max()
            .unwrap_or_default();
        SpeakerStats {
            streams: talks.talks.len(),
            packets: all.packets,
            buffered_ms,
            target_ms,
            lost: all.lost,
            stalls: all.stalls,
            late: all.late,
            duplicates: all.duplicates,
            dropped: all.dropped,
            at_most: talks.talks.values().filter(|t| t.into.at_most()).count(),
        }
    }
}

impl Talks {
    fn limits(&self, channel: u32) -> Limits {
        self.channels.get(&channel).copied().unwrap_or(self.site)
    }

    /// The site's settings from here on, each talker's as its channel now has them.
    fn set_site(&mut self, site: Limits, now: i128) {
        self.site = site;
        for (key, t) in &mut self.talks {
            let limits = self.channels.get(&key.2).copied().unwrap_or(site);
            t.into.set_limits(limits, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_voice_audio::{Encoder, EncoderConfig};

    /// Talkers come and go within the most there may be, their counts are kept, and a
    /// channel's settings reach the talkers there and those to come. (No time passes that
    /// the test counts on.)
    #[test]
    fn talkers_come_and_go() {
        let mut coder = Encoder::new(EncoderConfig::handset(SPEAKER_RATE, 10)).unwrap();
        let packet = coder.encode(&[0.1; 960]).unwrap().to_vec();
        let speaker = Arc::new(Speaker::new());
        speaker.set_limits((40, 2_000), HashMap::new());
        speaker.set_volume(3, 0.5);
        for k in 0..MAX_TALKERS as u32 + 3 {
            speaker.put((1, k, 3), 0, packet.clone());
        }
        let st = speaker.stats();
        assert_eq!(st.streams, MAX_TALKERS);
        assert_eq!(st.packets, MAX_TALKERS as u64 + 3);
        assert_eq!(
            speaker.playing.lock_ok().speaker.delays().count(),
            MAX_TALKERS
        );
        speaker.set_limits((30, 900), HashMap::from([(7, (20, 500))]));
        speaker.set_site_limits((60, 1_000));
        assert_eq!(speaker.site_limits(), (60, 1_000));
        assert_eq!(speaker.talks.lock_ok().limits(3), (60, 1_000));
        assert_eq!(speaker.talks.lock_ok().limits(7), (20, 500));
        let mut out = [1.0; 480];
        speaker.playing.lock_ok().pull(&mut out, 0);
        assert!(out.iter().all(|x| x.is_finite()));
    }

    /// A link that stands still for 100 ms every 400 ms, where the channel allows no more
    /// than 60: the talker is counted as one whose delay is at its most, and not before.
    /// (On pretend time.)
    #[test]
    fn a_talker_at_its_channel_s_most_is_said() {
        const STEP: i128 = 10_000_000;
        const BEGIN: i128 = 1_000_000_000;
        let mut coder = Encoder::new(EncoderConfig::handset(SPEAKER_RATE, 10)).unwrap();
        let packet = coder.encode(&[0.1; 960]).unwrap().to_vec();
        let speaker = Speaker::new();
        speaker.set_limits((0, 60), HashMap::new());
        let key = (1, 1, 3);
        assert!(speaker.add(&mut speaker.talks.lock_ok(), key));
        // (20 ms a packet; what the link held comes at once.)
        let comes = |seq: u32| {
            let held = if seq >= 60 {
                5u32.saturating_sub(seq % 20)
            } else {
                0
            };
            BEGIN + i128::from(seq + 1 + held) * 2 * STEP
        };
        let mut seq = 0;
        for k in 0..1_200 {
            let now = BEGIN + k * STEP;
            {
                let mut talks = speaker.talks.lock_ok();
                let into = &mut talks.talks.get_mut(&key).unwrap().into;
                while comes(seq) <= now {
                    into.arrived(seq, packet.clone(), comes(seq));
                    seq += 1;
                }
                if into.next_look(now) == Some(0) {
                    into.tick(now);
                }
            }
            let mut out = [0.0f32; 480];
            let mut playing = speaker.playing.lock_ok();
            playing.speaker.pull(&mut [&mut out[..]], now, 0);
            drop(playing);
            if k == 110 {
                assert_eq!(speaker.stats().at_most, 0);
            }
        }
        assert_eq!(speaker.stats().at_most, 1);
    }

    /// How long the app's output holds the sound is part of the delay said. (The clock here
    /// is given, not the machine's.)
    #[test]
    fn the_output_s_time_is_in_the_delay_said() {
        let mut coder = Encoder::new(EncoderConfig::handset(SPEAKER_RATE, 10)).unwrap();
        let packet = coder.encode(&[0.1; 960]).unwrap().to_vec();
        let said = |held: i64| {
            let settings = TalkSettings::handset((40, 2_000));
            let (mut into, out) =
                talk(Decoder::new(false).unwrap(), 1, SPEAKER_RATE, settings).unwrap();
            let mut speaker = out::Speaker::new(1, SPEAKER_RATE, SpeakerSettings::default());
            assert!(speaker.add((1, 1, 1), out, 1.0).is_none());
            for k in 0..50u32 {
                let now = i128::from(k) * 20_000_000;
                into.arrived(k, packet.clone(), now);
                for half in 0..2 {
                    let mut out = [0.0f32; 480];
                    speaker.pull(&mut [&mut out[..]], now + half * 10_000_000, held);
                }
            }
            let (_, wanted, _) = speaker.delays().next().unwrap();
            wanted.total_ns()
        };
        let more = said(35_000_000) - said(0);
        assert!((more - 35_000_000).abs() < 1_000, "{more}");
    }

    /// Two talkers on two channels: each is heard at its channel's volume, and a volume that is
    /// no number changes nothing. (On pretend time.)
    #[test]
    fn talkers_are_mixed_at_their_channel_s_volume() {
        const STEP: i128 = 10_000_000;
        let mut coder = Encoder::new(EncoderConfig::handset(SPEAKER_RATE, 10)).unwrap();
        let packets: Vec<Vec<u8>> = (0..50)
            .map(|k| {
                let pcm: Vec<f32> = (0..960)
                    .map(|i| (k * 960 + i) as f32 / 48_000.0 * 500.0)
                    .map(|turns| 0.3 * (std::f32::consts::TAU * turns.fract()).sin())
                    .collect();
                coder.encode(&pcm).unwrap().to_vec()
            })
            .collect();
        // The level of the last half second, with these volumes for channels 3 and 7.
        let level = |of_3: f32, of_7: f32| {
            let speaker = Speaker::new();
            speaker.set_limits((40, 2_000), HashMap::from([(7, (20, 2_000))]));
            let keys = [(1, 10, 3), (1, 11, 7)];
            speaker.set_volume(3, of_3);
            for key in keys {
                assert!(speaker.add(&mut speaker.talks.lock_ok(), key));
            }
            // (One known before its talker came, one after.)
            speaker.set_volume(7, of_7);
            speaker.set_volume(7, f32::NAN);
            let mut heard = Vec::new();
            for k in 0..100 {
                let now = 1_000_000_000 + k * STEP;
                let mut talks = speaker.talks.lock_ok();
                for t in talks.talks.values_mut() {
                    if k % 2 == 0 {
                        let seq = k as u32 / 2;
                        t.into.arrived(seq, packets[seq as usize].clone(), now);
                    } else if t.into.next_look(now) == Some(0) {
                        t.into.tick(now);
                    }
                }
                drop(talks);
                let mut out = [0.0f32; 480];
                let mut playing = speaker.playing.lock_ok();
                playing.speaker.pull(&mut [&mut out[..]], now, 0);
                heard.extend_from_slice(&out);
            }
            let late = &heard[24_000..];
            (late.iter().map(|x| x * x).sum::<f32>() / late.len() as f32).sqrt()
        };
        assert_eq!(level(0.0, 0.0), 0.0);
        let (one, other) = (level(1.0, 0.0), level(0.0, 1.0));
        assert!((0.12..0.35).contains(&one), "one alone: {one}");
        assert!((0.12..0.35).contains(&other), "the other alone: {other}");
        let half = level(0.5, 0.0);
        assert!((half / one - 0.5).abs() < 0.05, "at half: {half} of {one}");
    }

    /// A tone that goes on by itself, as a talker played by time does.
    #[derive(Default)]
    struct Tone(u64);

    impl Play for Tone {
        fn pull(&mut self, out: &mut [f32], _held_ns: i64) {
            for x in out {
                *x = 0.3 * (self.0 as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin();
                self.0 += 1;
            }
        }

        fn passed(&mut self, samples: u64) {
            self.0 += samples;
        }
    }

    /// With the speaker held by another thread, the audio thread gets its block at once: the
    /// sound fades out, and in again where it is by then, with no step; each such block is
    /// counted. Never held, it is the speaker's sound as it is.
    #[test]
    fn a_held_speaker_is_never_waited_for() {
        const PULL: usize = 240;
        let play = |hold: &[usize]| {
            let (speaker, ear) = (Mutex::new(Tone::default()), Ear::default());
            let mut all = Vec::new();
            for k in 0..200 {
                let mut out = [0.0; PULL];
                // (Held by this very thread: a pull that waited would never come back.)
                let held = hold.contains(&k).then(|| speaker.lock_ok());
                ear.pull(&speaker, &mut out, 0);
                drop(held);
                all.extend_from_slice(&out);
            }
            (all, ear.held())
        };
        let (whole, held) = play(&[]);
        assert_eq!(held, 0);
        let (cut, held) = play(&[100, 101, 143]);
        assert_eq!(held, 3);
        let at = |k: usize| k * PULL;
        assert_eq!(cut[..at(100)], whole[..at(100)]);
        // Silent once faded; after it the sound is where it would have been.
        let faded = at(100) + HELD_FADE as usize;
        assert!(cut[faded..at(102)].iter().all(|v| *v == 0.0));
        let back = at(102) + HELD_FADE as usize;
        assert_eq!(cut[back..at(143)], whole[back..at(143)]);
        // The tone's own slope is 0.017 a sample, the fade's at most 0.003.
        let step = cut.windows(2).fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(step < 0.04, "a step of {step}");
    }

    /// The wait for the next look: as asked, within its bounds.
    #[test]
    fn a_look_is_never_too_soon_or_too_late() {
        assert_eq!(until(-5), WAIT.0);
        assert_eq!(until(3_000_000), Duration::from_millis(3));
        assert_eq!(until(400_000_000), WAIT.1);
    }
}
