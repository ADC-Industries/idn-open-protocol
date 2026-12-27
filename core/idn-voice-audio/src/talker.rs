//! One talker played: its jitter buffer ([`crate::jitter`]), its Opus decoder, and the
//! frame being played, mono or stereo at 48 kHz, pulled in pieces of any length. Each
//! packet is decoded at its own length (10 or 20 ms, read from the packet: a site's
//! talkers may send either); a gap or nothing to play takes one packet's time.
//!
//! - **A stall**: concealed (Opus's loss concealment) for [`TalkerPolicy::stall_conceal_ms`],
//!   then quiet.
//! - **Catching up** (a resume's backlog, a stall's growth, a burst after a drop, a phone
//!   whose clock runs fast): while frames beyond the target wait, a frame that decodes
//!   near silent is skipped ([`SILENT_RMS`], at most [`SKIP_MAX`] in one go); past
//!   [`TalkerPolicy::splice_excess_ms`] two are played as one, crossfaded, at most one in
//!   [`SPLICE_EVERY`] (about 1.25× speed); past [`TalkerPolicy::hard_excess_ms`] (where
//!   set) the talker jumps back to its target at once, decoded through (the decoder's
//!   state runs on), crossfaded over one frame.
//! - **Fades** ([`TalkerPolicy::fade_ms`], where set): sound after silence (a talk's start,
//!   the end of a long underrun) fades in; the last frame concealed fades to silence.

use crate::SAMPLES_PER_MS;
use crate::jitter::{DEFAULT_UNIT, DESK_CONCEAL_MS, Jitter, Policy, Pop};
use crate::ogg::packet_samples;
use crate::opus::Decoder;
use std::io;

/// Frames played per splice at most (5 in, 4 out: 1.25×).
pub const SPLICE_EVERY: u32 = 4;
/// RMS below which a frame counts as silent for skipping (about −50 dBFS).
pub const SILENT_RMS: f32 = 0.003;
/// Silent frames skipped in one go at most.
pub const SKIP_MAX: usize = 4;
/// Packets played that wait to be freed at most ([`Talker::swap_spent`]).
pub const SPENT_ROOM: usize = 32;

/// A handset conceals a stall this long before going quiet, ms (Opus's concealment fades
/// anyway).
pub const HANDSET_STALL_CONCEAL_MS: u32 = 100;
/// A handset speeds speech up past this much beyond its target, ms (only silence is
/// skipped below it).
pub const HANDSET_SPLICE_EXCESS_MS: u32 = 100;
/// A desk input speeds speech up past this much beyond its target, ms.
pub const DESK_SPLICE_EXCESS_MS: u32 = 40;
/// A desk input jumps back to its target at once past this much beyond it, ms (a burst
/// after a drop).
pub const DESK_HARD_EXCESS_MS: u32 = 120;
/// A desk input's talker fades in (sound after silence) and out (the end of its
/// concealment) over this, ms.
pub const DESK_FADE_MS: u32 = 5;

/// How a talker plays beside its jitter buffer's [`Policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TalkerPolicy {
    pub jitter: Policy,
    /// A stall concealed this long, then quiet, ms.
    pub stall_conceal_ms: u32,
    /// Speech sped up (two frames as one) past this much beyond the target, ms.
    pub splice_excess_ms: u32,
    /// Back to the target at once past this much beyond it, ms; `None`: never.
    pub hard_excess_ms: Option<u32>,
    /// Fades in and out, ms; 0: none.
    pub fade_ms: u32,
}

impl TalkerPolicy {
    /// A handset (idn-voice-client): a reliable link's buffer, catching up gently.
    pub const HANDSET: TalkerPolicy = TalkerPolicy {
        jitter: Policy::HANDSET,
        stall_conceal_ms: HANDSET_STALL_CONCEAL_MS,
        splice_excess_ms: HANDSET_SPLICE_EXCESS_MS,
        hard_excess_ms: None,
        fade_ms: 0,
    };
    /// A live desk input (`voice-out`): gaps concealed, latency kept down hard, fades.
    pub const DESK: TalkerPolicy = TalkerPolicy {
        jitter: Policy::DESK,
        stall_conceal_ms: DESK_CONCEAL_MS,
        splice_excess_ms: DESK_SPLICE_EXCESS_MS,
        hard_excess_ms: Some(DESK_HARD_EXCESS_MS),
        fade_ms: DESK_FADE_MS,
    };
}

/// One talker: its jitter buffer, its decoder, and the frame being played.
pub struct Talker {
    jitter: Jitter,
    dec: Decoder,
    policy: TalkerPolicy,
    stereo_out: bool,
    /// The talker's packets' length, samples (the newest packet's): a lost frame and a
    /// wait are taken as one of these.
    unit: usize,
    /// The frame being played (left, right; only the first for mono), how far, and
    /// whether it holds sound.
    pcm: [Vec<f32>; 2],
    at: usize,
    heard: bool,
    spare: [Vec<f32>; 2],
    since_splice: u32,
    /// Packets played, for the thread that puts them in to free: room for [`SPENT_ROOM`],
    /// never grown (past it they are freed as they are played).
    spent: Vec<Vec<u8>>,
}

/// The packet of `p`, played, into `spent` while there is room.
fn done(p: Pop, spent: &mut Vec<Vec<u8>>) {
    if let Pop::Play(b) | Pop::Lost(Some(b)) = p
        && spent.len() < SPENT_ROOM
    {
        spent.push(b);
    }
}

/// The output channels in use of a frame.
fn used(c: &[Vec<f32>; 2], stereo: bool) -> &[Vec<f32>] {
    if stereo { &c[..] } else { &c[..1] }
}

fn rms(c: &[Vec<f32>]) -> f32 {
    let n = c.iter().map(Vec::len).sum::<usize>().max(1) as f32;
    (c.iter().flatten().map(|v| v * v).sum::<f32>() / n).sqrt()
}

/// One frame of what `p` says into `out` (as long as its packet, or `unit` for a frame
/// lost, a wait or silence): whether it holds sound. A stall is concealed up to `conceal`
/// frames of it.
fn decode(
    dec: &mut Decoder,
    stereo_out: bool,
    unit: usize,
    conceal: u32,
    p: &Pop,
    out: &mut [Vec<f32>; 2],
) -> bool {
    let silence = |out: &mut [Vec<f32>; 2]| {
        for c in out.iter_mut() {
            c.clear();
            c.resize(unit, 0.0);
        }
        false
    };
    let (packet, fec, len) = match p {
        Pop::Silence => return silence(out),
        Pop::Play(b) => (Some(b.as_slice()), false, packet_samples(b).unwrap_or(unit)),
        Pop::Lost(Some(next)) => (Some(next.as_slice()), true, unit),
        Pop::Lost(None) => (None, false, unit),
        Pop::Stall(n) if *n <= conceal => (None, false, unit),
        Pop::Stall(_) => return silence(out),
    };
    let got = if stereo_out {
        let [l, r] = &mut *out;
        dec.decode_stereo_quiet(packet, fec, len, l, r)
    } else {
        out[0].resize(len, 0.0);
        dec.decode_mono_quiet(packet, fec, &mut out[0])
    };
    // (A packet that doesn't decode: quiet for its frame.)
    if !got || out[0].is_empty() {
        return silence(out);
    }
    true
}

/// `a` fading into `b` over `a`'s length (of different lengths: `b` after `a`).
fn crossfade(a: &mut Vec<f32>, b: &[f32]) {
    if a.len() == b.len() {
        let n = a.len() as f32;
        for (i, (o, s)) in a.iter_mut().zip(b).enumerate() {
            let w = i as f32 / n;
            *o = *o * (1.0 - w) + s * w;
        }
    } else {
        a.extend_from_slice(b);
    }
}

impl Talker {
    /// A talker whose stream is stereo (`stream_stereo`: a Voice IEM channel) or mono,
    /// played as stereo (`stereo_out`) or mono (a stereo stream mixed down), its jitter
    /// buffer starting at `start_ms` and growing to `max_ms` at most.
    pub fn new(
        stream_stereo: bool,
        stereo_out: bool,
        (start_ms, max_ms): (u32, u32),
        policy: TalkerPolicy,
    ) -> io::Result<Talker> {
        Ok(Talker {
            jitter: Jitter::new(start_ms, max_ms, policy.jitter),
            // (Played as stereo: a stereo decoder, which takes a mono stream too.)
            dec: Decoder::new(stream_stereo || stereo_out)?,
            policy,
            stereo_out,
            unit: DEFAULT_UNIT as usize,
            pcm: [Vec::new(), Vec::new()],
            at: 0,
            heard: false,
            spare: [Vec::new(), Vec::new()],
            since_splice: SPLICE_EVERY,
            spent: Vec::with_capacity(SPENT_ROOM),
        })
    }

    /// The packets played, for `empty` (an empty list with [`SPENT_ROOM`]): a program that
    /// plays on a sound card's thread takes them with each packet it puts in, and frees
    /// them with its own lock let go.
    pub fn swap_spent(&mut self, empty: &mut Vec<Vec<u8>>) {
        debug_assert!(empty.is_empty() && empty.capacity() >= SPENT_ROOM);
        std::mem::swap(&mut self.spent, empty);
    }

    pub fn jitter(&self) -> &Jitter {
        &self.jitter
    }

    pub fn jitter_mut(&mut self) -> &mut Jitter {
        &mut self.jitter
    }

    /// New jitter settings (a channel's changed).
    pub fn set_limits(&mut self, start_ms: u32, max_ms: u32) {
        self.jitter.set_limits(start_ms, max_ms);
    }

    /// Nothing waiting and not playing.
    pub fn idle(&self) -> bool {
        self.jitter.idle()
    }

    /// A packet came (its own length taken as the talker's frame).
    pub fn push(&mut self, seq: u32, packet: Vec<u8>) {
        if let Some(n) = packet_samples(&packet) {
            self.unit = n;
            self.jitter.set_unit(n as u32);
        }
        self.jitter.push(seq, packet);
    }

    /// Stall frames concealed at most.
    fn stall_conceal(&self) -> u32 {
        self.jitter.count(self.policy.stall_conceal_ms)
    }

    fn pop_into_spare(&mut self) -> bool {
        let p = self.jitter.pop();
        let c = self.stall_conceal();
        let sound = decode(
            &mut self.dec,
            self.stereo_out,
            self.unit,
            c,
            &p,
            &mut self.spare,
        );
        done(p, &mut self.spent);
        sound
    }

    fn splice_spare(&mut self) {
        let [a, b] = &mut self.pcm;
        crossfade(a, &self.spare[0]);
        if self.stereo_out {
            crossfade(b, &self.spare[1]);
        }
    }

    /// The next frame into `pcm`.
    fn refill(&mut self) {
        self.at = 0;
        let p = self.jitter.pop();
        let conceal = self.stall_conceal();
        let played = matches!(p, Pop::Play(_));
        let last_concealed = matches!(p, Pop::Stall(n) if n == conceal);
        let was = self.heard;
        self.heard = decode(
            &mut self.dec,
            self.stereo_out,
            self.unit,
            conceal,
            &p,
            &mut self.pcm,
        );
        done(p, &mut self.spent);
        let fade = (self.policy.fade_ms * SAMPLES_PER_MS) as usize;
        let chans = if self.stereo_out { 2 } else { 1 };
        if fade > 0 && self.heard && !was {
            // Sound after silence (a talk's start, the end of a long underrun): faded in.
            for c in self.pcm[..chans].iter_mut() {
                for (i, v) in c.iter_mut().take(fade).enumerate() {
                    *v *= i as f32 / fade as f32;
                }
            }
        }
        if fade > 0 && self.heard && last_concealed {
            // The last frame concealed: down to silence by its end.
            for c in self.pcm[..chans].iter_mut() {
                let n = c.len();
                let from = n.saturating_sub(fade);
                let span = (n - from).max(1) as f32;
                for (k, v) in c[from..].iter_mut().enumerate() {
                    *v *= (n - from - k) as f32 / span;
                }
            }
        }
        if !self.heard || !played {
            return;
        }
        self.since_splice = self.since_splice.saturating_add(1);
        if self.jitter.excess() == 0 {
            return;
        }
        // Far behind (a burst after a drop): back to the target at once, decoded through
        // (the decoder's state runs on), this frame fading into the last one taken.
        if let Some(hard) = self.policy.hard_excess_ms
            && self.jitter.excess_ms() >= hard
        {
            // Whether the last frame taken holds sound (else this one plays on as it is).
            let mut sound = false;
            // (Each pop takes a frame off the span; bounded all the same.)
            for _ in 0..self.jitter.max_frames() {
                if self.jitter.excess() == 0 {
                    break;
                }
                sound = self.pop_into_spare();
            }
            if sound {
                self.splice_spare();
            }
            self.since_splice = 0;
            return;
        }
        // Behind: silent frames go, while more than the target waits.
        let mut skipped = 0;
        while rms(used(&self.pcm, self.stereo_out)) < SILENT_RMS
            && self.jitter.excess() > 0
            && skipped < SKIP_MAX
        {
            let p = self.jitter.pop();
            let sound = decode(
                &mut self.dec,
                self.stereo_out,
                self.unit,
                conceal,
                &p,
                &mut self.pcm,
            );
            done(p, &mut self.spent);
            if !sound {
                self.heard = false;
                return;
            }
            skipped += 1;
        }
        // Further behind: two frames as one, the first fading into the second.
        if self.jitter.excess_ms() >= self.policy.splice_excess_ms
            && self.since_splice >= SPLICE_EVERY
            && self.pop_into_spare()
        {
            self.splice_spare();
            self.since_splice = 0;
        }
    }

    /// The talker's next samples added into `out` at `gain` (one slice per output
    /// channel, all as long: one for mono, two for stereo): whether any of them held
    /// sound.
    pub fn mix_into(&mut self, out: &mut [&mut [f32]], gain: f32) -> bool {
        let n = out.first().map_or(0, |o| o.len());
        let chans = if self.stereo_out { 2 } else { 1 };
        let mut sound = false;
        let mut done = 0;
        while done < n {
            if self.at >= self.pcm[0].len() {
                self.refill();
                if self.pcm[0].is_empty() {
                    break;
                }
            }
            let k = (n - done).min(self.pcm[0].len() - self.at);
            if self.heard {
                for (o, c) in out.iter_mut().zip(&self.pcm[..chans]) {
                    for (d, v) in o[done..done + k].iter_mut().zip(&c[self.at..self.at + k]) {
                        *d += v * gain;
                    }
                }
                sound = true;
            }
            self.at += k;
            done += k;
        }
        sound
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opus::{EncoderConfig, StreamEncoder};

    fn level(l: &[f32], r: &[f32]) -> f32 {
        rms(&[l.to_vec(), r.to_vec()])
    }

    /// `n` 20 ms Opus packets of a tone, as a feed codes them.
    fn tone_packets(n: usize) -> Vec<Vec<u8>> {
        let mut enc = StreamEncoder::new(EncoderConfig::feed(64), 20).unwrap();
        let tone: Vec<f32> = (0..960 * (n + 2))
            .map(|i| 0.3 * (i as f32 * 2.0 * std::f32::consts::PI * 300.0 / 48_000.0).sin())
            .collect();
        let mut p = enc.push(&[tone.clone(), tone]).unwrap();
        p.truncate(n);
        p
    }

    fn desk_talker() -> Talker {
        Talker::new(false, true, (40, 300), TalkerPolicy::DESK).unwrap()
    }

    /// A burst after a drop (a second of held sound at once) doesn't pin the desk's
    /// latency: within a few frames of steady sending the talker is back near its target.
    #[test]
    fn a_burst_after_a_drop_comes_back_down() {
        let packets = tone_packets(200);
        let mut t = desk_talker();
        let (mut l, mut r) = (vec![0f32; 960], vec![0f32; 960]);
        let mut seq = 0u32;
        let mut next = packets.iter().cycle();
        let mut send = |t: &mut Talker, seq: &mut u32| {
            t.push(*seq, next.next().unwrap().clone());
            *seq += 1;
        };
        for _ in 0..20 {
            send(&mut t, &mut seq);
            t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
        }
        // The link drops for a second and its sound comes at once.
        for _ in 0..50 {
            l.fill(0.0);
            r.fill(0.0);
            t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
        }
        for _ in 0..50 {
            send(&mut t, &mut seq);
        }
        assert!(t.jitter().excess_ms() >= DESK_HARD_EXCESS_MS);
        for _ in 0..5 {
            send(&mut t, &mut seq);
            t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
        }
        assert!(
            t.jitter().excess_ms() < DESK_SPLICE_EXCESS_MS,
            "{} ms beyond the target",
            t.jitter().excess_ms()
        );
        assert!(t.jitter().target() <= Jitter::new(300, 300, Policy::DESK).target());
        // And sound plays on.
        l.fill(0.0);
        r.fill(0.0);
        send(&mut t, &mut seq);
        t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
        assert!(level(&l, &r) > 0.1, "rms {}", level(&l, &r));
    }

    /// Packets played are kept for the thread that puts them in, in a list whose room never
    /// grows.
    #[test]
    fn packets_played_are_given_back() {
        let mut t = desk_talker();
        let (mut l, mut r) = (vec![0f32; 960], vec![0f32; 960]);
        for (k, p) in tone_packets(SPENT_ROOM + 20).into_iter().enumerate() {
            t.push(k as u32, p);
            t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
        }
        let mut mine = Vec::with_capacity(SPENT_ROOM);
        t.swap_spent(&mut mine);
        assert_eq!(mine.len(), SPENT_ROOM, "full, not grown");
        assert!(t.spent.is_empty() && t.spent.capacity() >= SPENT_ROOM);
    }

    /// A lost packet in the middle of a talk is concealed (sound, not a hole), and a talk's
    /// start is faded in.
    #[test]
    fn a_lost_packet_is_concealed_not_cut() {
        let packets = tone_packets(30);
        let mut t = desk_talker();
        let mut quietest = f32::MAX;
        let mut started = false;
        for (k, p) in packets.iter().enumerate() {
            // One packet a frame, as they come; the 16th lost.
            if k != 15 {
                t.push(k as u32, p.clone());
            }
            let (mut l, mut r) = (vec![0f32; 960], vec![0f32; 960]);
            t.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
            let level = level(&l, &r);
            if !started && level > 0.0 {
                started = true;
                assert!(l[0].abs() < 1e-6, "faded in");
            }
            if k >= 4 {
                quietest = quietest.min(level);
            }
        }
        assert_eq!(t.jitter().counters.lost, 1);
        assert!(quietest > 0.05, "a hole: rms {quietest}");
    }

    /// A handset's backlog (a resume's: 3 s at once) is caught up faster than real time,
    /// with sound all along; silence is skipped quicker still.
    #[test]
    fn a_handset_s_backlog_is_caught_up() {
        for (amp, most) in [(0.3, 125), (0.0, 40)] {
            let mut enc = StreamEncoder::new(EncoderConfig::handset(48_000, 10), 20).unwrap();
            let tone: Vec<f32> = (0..960 * 150)
                .map(|i| amp * (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin())
                .collect();
            let mut t = Talker::new(false, false, (200, 2000), TalkerPolicy::HANDSET).unwrap();
            for (i, p) in enc.push(&[tone]).unwrap().into_iter().enumerate() {
                t.push(i as u32, p);
            }
            let mut out = vec![0f32; 960];
            let mut pulls = 0;
            while t.jitter().waiting_ms() > 200 + 100 {
                out.fill(0.0);
                let sound = t.mix_into(&mut [&mut out[..]], 1.0);
                pulls += 1;
                if amp > 0.0 {
                    assert!(sound && rms(&[out.clone()]) > 0.05, "pull {pulls}");
                }
            }
            assert!(pulls < most, "{pulls} pulls to catch up");
        }
    }
}
