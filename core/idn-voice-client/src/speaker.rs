//! The speaker's side: one stream per (kind, talker, channel), each a talker of
//! idn-voice-audio (its jitter buffer and Opus decoder, played by the handset's rules:
//! [`TalkerPolicy::HANDSET`]), mixed into 48 kHz mono, each channel at its own volume.
//! Pulled by the app's audio thread; packets put in by the network's.
//!
//! Each stream decodes its packets at their own length (10 or 20 ms, read from each
//! packet: a site's talkers may send either), and the mix is made in [`STEP`]s. Catching
//! up (a resume's backlog, a stall's growth): silent frames skipped, and past
//! `HANDSET_SPLICE_EXCESS_MS` two played as one (idn_voice_audio::talker).

use crate::LockOk as _;
use idn_voice_audio::jitter::Counters;
use idn_voice_audio::talker::SPENT_ROOM;
use idn_voice_audio::{Talker, TalkerPolicy, soft_clip};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The mix's step: 10 ms at 48 kHz.
pub const STEP: usize = 480;
/// An idle stream's decoder is let go after this many steps (30 s).
const FORGET_STEPS: u32 = 3_000;
/// Streams decoded at most (a decoder each); past it the longest idle is let go.
const MAX_STREAMS: usize = 32;

/// One stream's key: kind, talker, channel.
pub(crate) type Key = (u8, u32, u32);

struct Stream {
    talker: Talker,
    /// Steps idle.
    idle_for: u32,
    channel: u32,
}

/// Jitter settings, ms: (start, max).
pub(crate) type Limits = (u32, u32);

/// What the speaker reports.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpeakerStats {
    pub streams: usize,
    pub packets: u64,
    /// The most waiting in any stream, and its target, ms.
    pub buffered_ms: u32,
    pub target_ms: u32,
    pub lost: u64,
    pub stalls: u64,
    pub late: u64,
    pub duplicates: u64,
    pub dropped: u64,
}

pub(crate) struct Speaker {
    streams: HashMap<Key, Stream>,
    /// The site's jitter settings, and each channel's own.
    site: Limits,
    channels: HashMap<u32, Limits>,
    volumes: HashMap<u32, f32>,
    /// The mixed step being handed out, and how far.
    frame: Vec<f32>,
    at: usize,
    /// Counters of streams let go.
    gone: Counters,
    /// Streams idle too long, for the network's thread to free: room for [`MAX_STREAMS`],
    /// never grown.
    let_go: Vec<Talker>,
}

/// How long the app's audio thread looks again for a speaker held by another thread, which
/// holds it for a few µs unless it is set aside: no longer.
const LOOK: Duration = Duration::from_micros(100);
/// The fade to silence while the speaker can't be had, and back: 2.5 ms, in samples.
const HELD_FADE: u32 = 120;

/// The app's audio thread's side of the speaker, which never waits for the lock. While
/// another thread holds it (one set aside by a busy machine), the last sample fades to
/// silence; the sound then goes on from where it was, faded in. (Written by the audio
/// thread alone: atomics, to be shared.)
#[derive(Default)]
pub(crate) struct Ear {
    /// The last sample from the speaker, as bits.
    last: AtomicU32,
    /// How far the fade is down: 0 the sound in full, [`HELD_FADE`] silence.
    down: AtomicU32,
    /// Pulls that found the speaker held.
    held: AtomicU64,
}

impl Ear {
    /// Fills `out` from `speaker`, at once.
    pub fn pull(&self, speaker: &Mutex<Speaker>, out: &mut [f32]) {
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
            sp.pull(out);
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

/// A packet from the server into `speaker`. A new talker's stream (its decoder) is made,
/// and one let go for it freed, with the lock not held: the app's audio thread takes it for
/// every block it plays, and the talkers heard at that moment could click.
pub(crate) fn put(speaker: &Mutex<Speaker>, key: Key, seq: u32, packet: Vec<u8>) {
    // What the audio thread is done with, freed here once the lock is let go: the stream's
    // packets played, and a stream idle too long (one a packet).
    let mut spent = Vec::with_capacity(SPENT_ROOM);
    let (limits, _idle) = {
        let mut guard = speaker.lock_ok();
        let sp = &mut *guard;
        let idle = sp.let_go.pop();
        if let Some(s) = sp.streams.get_mut(&key) {
            s.talker.swap_spent(&mut spent);
            s.push(seq, packet);
            drop(guard);
            return;
        }
        (sp.limits(key.2), idle)
    };
    // (An IEM channel's stream is stereo, mixed down here.)
    let Ok(talker) = Talker::new(key.0 == 3, false, limits, TalkerPolicy::HANDSET) else {
        return;
    };
    let gone = speaker.lock_ok().add(key, talker, limits, seq, packet);
    drop(gone);
}

impl Stream {
    fn push(&mut self, seq: u32, packet: Vec<u8>) {
        self.idle_for = 0;
        self.talker.push(seq, packet);
    }
}

impl Speaker {
    pub fn new() -> Speaker {
        Speaker {
            // (Room for them all: it never grows with the lock held.)
            streams: HashMap::with_capacity(MAX_STREAMS + 1),
            site: (200, 2000),
            channels: HashMap::new(),
            volumes: HashMap::new(),
            frame: vec![0.0; STEP],
            at: STEP,
            gone: Counters::default(),
            let_go: Vec::with_capacity(MAX_STREAMS),
        }
    }

    /// The site's jitter settings.
    pub fn site_limits(&self) -> Limits {
        self.site
    }

    fn limits(&self, channel: u32) -> Limits {
        self.channels.get(&channel).copied().unwrap_or(self.site)
    }

    /// The site's jitter settings and each channel's (from `hello` and `channels`).
    pub fn set_limits(&mut self, site: Limits, channels: HashMap<u32, Limits>) {
        self.site = site;
        self.channels = channels;
        for s in self.streams.values_mut() {
            let (start, max) = self.channels.get(&s.channel).copied().unwrap_or(site);
            s.talker.set_limits(start, max);
        }
    }

    /// The site's jitter settings alone (a `settings` or `link` message's `link` block):
    /// each channel's own kept, every stream playing now set again.
    pub fn set_site_limits(&mut self, site: Limits) {
        let channels = std::mem::take(&mut self.channels);
        self.set_limits(site, channels);
    }

    pub fn set_volume(&mut self, channel: u32, gain: f32) {
        // (A NaN would silence the whole mix through the sum.)
        if gain.is_finite() {
            self.volumes.insert(channel, gain.clamp(0.0, 4.0));
        }
    }

    /// A replay ended: its stream's next frames may count from 0 again.
    pub fn replay_ended(&mut self) {
        for (k, s) in self.streams.iter_mut() {
            if k.0 == 2 {
                s.talker.jitter_mut().end();
            }
        }
    }

    /// The stream `key` with its first packet, its `talker` made for `limits`. Gives back a
    /// talker no longer wanted, for the caller to free once the lock is let go: the one quiet
    /// longest when there are as many as may be, or `talker` itself when the stream came
    /// meanwhile.
    fn add(
        &mut self,
        key: Key,
        mut talker: Talker,
        limits: Limits,
        seq: u32,
        packet: Vec<u8>,
    ) -> Option<Talker> {
        if let Some(s) = self.streams.get_mut(&key) {
            s.push(seq, packet);
            return Some(talker);
        }
        let mut gone = None;
        if self.streams.len() >= MAX_STREAMS {
            // (With its counters.)
            let quietest = self
                .streams
                .iter()
                .max_by_key(|(_, s)| (s.talker.idle(), s.idle_for))
                .map(|(k, _)| *k);
            if let Some(s) = quietest.and_then(|k| self.streams.remove(&k)) {
                self.gone.add(&s.talker.jitter().counters);
                gone = Some(s.talker);
            }
        }
        // (The settings changed while it was made.)
        let (start, max) = self.limits(key.2);
        if (start, max) != limits {
            talker.set_limits(start, max);
        }
        let mut stream = Stream {
            talker,
            idle_for: 0,
            channel: key.2,
        };
        stream.push(seq, packet);
        self.streams.insert(key, stream);
        gone
    }

    /// Fills `out` with the mix.
    pub fn pull(&mut self, out: &mut [f32]) {
        let mut done = 0;
        while done < out.len() {
            if self.at == STEP {
                self.mix();
            }
            let n = (out.len() - done).min(STEP - self.at);
            out[done..done + n].copy_from_slice(&self.frame[self.at..self.at + n]);
            self.at += n;
            done += n;
        }
    }

    /// The next step.
    fn mix(&mut self) {
        self.frame.fill(0.0);
        self.at = 0;
        // (One a step, and only while there is room to hand it over: nothing is made or
        // freed on the audio thread.)
        let mut forget = None;
        for (k, s) in self.streams.iter_mut() {
            let gain = self.volumes.get(&s.channel).copied().unwrap_or(1.0);
            s.talker.mix_into(&mut [&mut self.frame[..]], gain);
            if s.talker.idle() {
                s.idle_for += 1;
                if s.idle_for > FORGET_STEPS {
                    forget = Some(*k);
                }
            }
        }
        if self.let_go.len() < MAX_STREAMS
            && let Some(s) = forget.and_then(|k| self.streams.remove(&k))
        {
            self.gone.add(&s.talker.jitter().counters);
            self.let_go.push(s.talker);
        }
        // Talkers together may pass full scale: held to it softly, not wrapped.
        soft_clip(&mut self.frame);
    }

    pub fn stats(&self) -> SpeakerStats {
        let mut all = self.gone;
        let mut st = SpeakerStats {
            streams: self.streams.len(),
            ..SpeakerStats::default()
        };
        for s in self.streams.values() {
            let j = s.talker.jitter();
            all.add(&j.counters);
            let w = j.waiting_ms();
            if w >= st.buffered_ms {
                st.buffered_ms = w;
                st.target_ms = j.target_ms();
            }
        }
        st.packets = all.packets;
        st.lost = all.lost;
        st.stalls = all.stalls;
        st.late = all.late;
        st.duplicates = all.duplicates;
        st.dropped = all.dropped;
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_voice_audio::{Encoder, EncoderConfig};

    fn speaker(site: Limits, channels: HashMap<u32, Limits>) -> Mutex<Speaker> {
        let mut sp = Speaker::new();
        sp.set_limits(site, channels);
        Mutex::new(sp)
    }

    /// 20 ms at 48 kHz.
    const F20: usize = 960;

    /// `frames` packets of `ms` of a 440 Hz tone.
    fn tone_ms(frames: usize, amp: f32, ms: usize) -> Vec<Vec<u8>> {
        let n = 48 * ms;
        let mut enc = Encoder::new(EncoderConfig::handset(48_000, 10)).unwrap();
        let pcm: Vec<f32> = (0..frames * n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        pcm.chunks(n)
            .map(|c| enc.encode(c).unwrap().to_vec())
            .collect()
    }

    fn tone(frames: usize, amp: f32) -> Vec<Vec<u8>> {
        tone_ms(frames, amp, 20)
    }

    fn rms_of(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn two_talkers_are_mixed_at_their_channel_s_volume() {
        let sp = speaker((40, 2000), HashMap::from([(7, (20, 2000))]));
        sp.lock_ok().set_volume(7, 0.0);
        let a = tone(50, 0.3);
        for (i, p) in a.iter().enumerate() {
            put(&sp, (1, 10, 3), i as u32, p.clone());
            put(&sp, (1, 11, 7), i as u32, p.clone());
        }
        // Odd lengths, as an audio callback asks.
        let mut out = vec![0.0; 48_000 / 2];
        for c in out.chunks_mut(333) {
            sp.lock_ok().pull(c);
        }
        let loud = rms_of(&out[F20 * 10..F20 * 20]);
        assert!(loud > 0.12 && loud < 0.35, "rms {loud}: one talker heard");
        assert_eq!(sp.lock_ok().stats().streams, 2);
    }

    /// A talker of 10 ms packets and one of 20 ms are each heard for as long as they
    /// talked.
    #[test]
    fn packets_of_10_and_20_ms_play_for_their_own_length() {
        for ms in [10, 20] {
            let sp = speaker((20, 2000), HashMap::new());
            // One second, each packet as it comes in real time.
            let packets = tone_ms(1000 / ms, 0.3, ms);
            let mut out = vec![0.0; STEP];
            let mut loud = 0;
            for step in 0..150 {
                let i = step * 10 / ms;
                if (step * 10) % ms == 0 && i < packets.len() {
                    put(&sp, (1, 5, 1), i as u32, packets[i].clone());
                }
                sp.lock_ok().pull(&mut out);
                if rms_of(&out) > 0.05 {
                    loud += 1;
                }
            }
            // 100 steps of 10 ms, give or take the edges and the codec's start.
            assert!((97..=102).contains(&loud), "{ms} ms: {loud} steps of sound");
            assert_eq!(sp.lock_ok().stats().packets as usize, 1000 / ms);
        }
    }

    #[test]
    fn a_backlog_is_caught_up_faster_than_real_time() {
        let sp = speaker((200, 2000), HashMap::new());
        // 3 s of a resume's backlog at once.
        for (i, p) in tone(150, 0.3).iter().enumerate() {
            put(&sp, (1, 5, 1), i as u32, p.clone());
        }
        let mut out = vec![0.0; F20];
        let mut pulls = 0;
        while sp.lock_ok().stats().buffered_ms > 200 + 100 {
            sp.lock_ok().pull(&mut out);
            pulls += 1;
            assert!(rms_of(&out) > 0.05, "pull {pulls}: sound all along");
        }
        // 150 frames down to ~15 in about 4 frames of output per 5 of input.
        assert!(pulls < 125, "{pulls} pulls to catch up");
        // Silence is skipped quicker still.
        let sp = speaker((200, 2000), HashMap::new());
        for (i, p) in tone(150, 0.0).iter().enumerate() {
            put(&sp, (1, 5, 1), i as u32, p.clone());
        }
        let mut pulls = 0;
        while sp.lock_ok().stats().buffered_ms > 200 + 100 {
            sp.lock_ok().pull(&mut out);
            pulls += 1;
        }
        assert!(pulls < 40, "{pulls} pulls to skip silence");
    }

    /// With the speaker held by another thread, the audio thread gets its block at once: the
    /// sound fades out, and in again from where it was, with no step; each such block is
    /// counted. Never held, it is the speaker's sound as it is.
    #[test]
    fn a_held_speaker_is_never_waited_for() {
        let play = |hold: &[usize]| {
            let sp = speaker((40, 2000), HashMap::new());
            let ear = Ear::default();
            let packets = tone(50, 0.3);
            let mut all = Vec::new();
            // A second in pulls of 5 ms, each packet as it comes in real time.
            for k in 0..200 {
                if k % 4 == 0 {
                    put(&sp, (1, 5, 1), k as u32 / 4, packets[k / 4].clone());
                }
                let mut out = [0.0; 240];
                // (Held by this very thread: a pull that waited would never come back.)
                let held = hold.contains(&k).then(|| sp.lock_ok());
                ear.pull(&sp, &mut out);
                drop(held);
                all.extend_from_slice(&out);
            }
            (all, ear.held())
        };
        let (whole, held) = play(&[]);
        assert_eq!(held, 0);
        let (cut, held) = play(&[100, 101, 143]);
        assert_eq!(held, 3);
        let at = |k: usize| k * 240;
        assert_eq!(cut[..at(100)], whole[..at(100)]);
        // Silent once faded, and the sound goes on after it, none of it lost.
        let faded = at(100) + HELD_FADE as usize;
        assert!(cut[faded..at(102)].iter().all(|v| *v == 0.0));
        let back = at(102) + HELD_FADE as usize;
        assert_eq!(cut[back..at(143)], whole[back - 480..at(143) - 480]);
        assert!(rms_of(&cut[at(110)..at(140)]) > 0.1);
        // The tone's own slope is 0.017 a sample, the fade's at most 0.003.
        let step = cut[at(60)..at(180)]
            .windows(2)
            .fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(step < 0.04, "a step of {step}");
    }

    /// A new talker past the most there may be takes the place of the one quiet longest,
    /// which is given back with its counters kept; one that came meanwhile stays, and the
    /// second is given back.
    #[test]
    fn a_talker_let_go_is_given_back() {
        let sp = speaker((40, 2000), HashMap::from([(7, (60, 2000))]));
        let packet = tone(1, 0.3).remove(0);
        for k in 0..MAX_STREAMS as u32 {
            put(&sp, (1, k, 3), 0, packet.clone());
        }
        let made = || Talker::new(false, false, (40, 2000), TalkerPolicy::HANDSET).unwrap();
        let mut sp = sp.lock_ok();
        let again = sp.add((1, 0, 3), made(), (40, 2000), 1, packet.clone());
        assert!(again.is_some(), "the one there stays");
        assert_eq!(sp.stats().packets, MAX_STREAMS as u64 + 1);
        let gone = sp.add((1, 99, 7), made(), (40, 2000), 0, packet.clone());
        assert!(gone.is_some(), "one goes for it");
        let st = sp.stats();
        assert_eq!(st.streams, MAX_STREAMS);
        assert_eq!(st.packets, MAX_STREAMS as u64 + 2, "its count kept");
        assert_eq!(
            sp.streams[&(1, 99, 7)].talker.jitter().target_ms(),
            60,
            "its channel's settings, changed while it was made"
        );
    }
}
