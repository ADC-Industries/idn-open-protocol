//! A talker on the sound engine's parts (`idn-sound`): each packet decoded as it comes,
//! its samples in a timed ring at their numbers, played when their time has come.
//!
//! - [`TalkIn`] is where packets arrive (the network's side). A Voice packet says its
//!   place in the talk and nothing of a clock, so the talker's count of samples is fitted
//!   to this machine's time by when packets arrive (`idn_sound::fit`), and how late they
//!   come beyond that is learned (`idn_sound::delay::Learned`).
//! - [`TalkOut`] is where they are played (the sound card's side), at the talker's own
//!   delay. One converter (`idn_sound::play`) evens out the talker's clock and the
//!   card's together: a talker's ring keeps the talker's own numbers, so none is needed
//!   on the way in.
//! - [`out::Speaker`] adds the talkers together for one card and ends in the engine's last
//!   stage. [`mic::ToRate`] is the engine's converter for a microphone at a rate Opus
//!   doesn't code.
//!
//! Time is an argument everywhere (`now`, nanoseconds of any steady clock, the same one
//! for both sides). Nothing here has a thread, a card or a socket.
//!
//! # Two counts
//!
//! A talk stops and starts, and its packets are numbered as if it had not. A link that was
//! dead for a while brings everything it held at once. The first packet after each looks
//! the same: far too late. So:
//!
//! - The **talker's count** is where a sample lies on the talker's clock. A packet that
//!   missed its time by far is taken as a new talk: the count moves on by the pause. If the
//!   packets after it then come faster than they can have been spoken, it was a held link,
//!   and the count is taken back by as much as they are early.
//! - The **ring's count** is where a sample is written. It never goes back. What it stands
//!   ahead of the talker's count is sound that waits behind live
//!   ([`TalkIn::behind_ns`]), and is caught up on as [`Backlog`] says.
//!
//! # Packets out of order, late and lost
//!
//! A packet is decoded as it comes if all before it were. If one before it is missing, it
//! waits coded, and so do those after it, until the missing one's playing time has come:
//! if it comes by then, all are decoded in order and nothing is lost.
//!
//! At its playing time a frame that is not there is made up by the codec, so that
//! something is there when the card asks: from the packet after it if that one came (its
//! error correction), else from what was heard before ([`TalkSettings::conceal_ms`] at
//! most in a row; then the playing end fades out, and in again when there is sound). A
//! packet that comes after that is counted late and not played.
//!
//! So [`TalkIn::tick`] is wanted at certain moments, also if no packet comes:
//! [`TalkIn::next_look`] says when. Looked at later than that, the playing end covers the
//! first moments by itself.

pub mod mic;
pub mod out;
#[cfg(test)]
mod tests;

use crate::jitter::{
    CONCEAL_MS, Counters, DEFAULT_UNIT, DESK_MAX_WAIT_MS, HANDSET_MAX_WAIT_MS, IDLE_MS, SeqExtend,
};
use crate::ogg::packet_samples;
use crate::opus::Decoder;
use crate::{RATE, SAMPLES_PER_MS};
use idn_sound::conceal::ConcealSettings;
use idn_sound::convert::Position;
use idn_sound::delay::{Delay, Held, HoldSettings, LearnSettings, Learned, NetWait, Part};
use idn_sound::fit::{Fit, FitSettings};
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::{Reader, Writer, ring};
use idn_sound::still::Still;
use idn_sound::time::{Ns, length_ns, sample_at, samples_up};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

const MS: i64 = 1_000_000;

/// Packets played per splice at most (5 in, 4 out: 1.25×).
const SPLICE_EVERY: u32 = 4;
/// RMS below which a packet counts as silent for skipping (about −50 dBFS).
const SILENT_RMS: f32 = 0.003;
/// Silent packets skipped in one go at most.
const SKIP_MAX: usize = 4;
/// A handset speeds speech up past this much behind live, ms (only silence is skipped below
/// it).
const HANDSET_SPLICE_EXCESS_MS: u32 = 100;
/// A desk input speeds speech up past this much behind live, ms.
const DESK_SPLICE_EXCESS_MS: u32 = 40;
/// A desk input goes back to live at once past this much behind it, ms (a burst after a
/// drop).
const DESK_HARD_EXCESS_MS: u32 = 120;

/// The fit's whole samples and the playing end's may differ by this much: a missing frame is
/// made up so much before the last moment.
const ROUNDING: i64 = 4;

/// Milliseconds as samples at [`RATE`].
fn ms_samples(ms: u32) -> i64 {
    i64::from(ms) * i64::from(SAMPLES_PER_MS)
}

/// A length of time as the nearest whole number of samples.
fn nearest(ns: Ns) -> i64 {
    sample_at(ns + Ns::from(length_ns(1, RATE) / 2), RATE)
}

/// How sound that waits behind live is caught up on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backlog {
    /// Sound waiting at most, ms: past it the oldest goes.
    pub max_wait_ms: u32,
    /// Silent packets are always left out while a packet's length or more waits. Past
    /// this much, ms, speech is sped up too: two packets as one, now and then.
    pub splice_ms: u32,
    /// Past this much, ms, back to live at once; `None`: never (all of it is heard).
    pub hard_ms: Option<u32>,
}

/// How a talker is received and played.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TalkSettings {
    /// What is allowed for the network at the start, and at most, ms: the channel's
    /// `jitter_start_ms` and `jitter_max_ms`.
    pub limits: (u32, u32),
    /// The most [`limits`](Self::limits) may ever ask for, ms: the ring's length follows
    /// it.
    pub ring_ms: u32,
    /// How lateness is learned. (Its first and its most come from `limits`.)
    pub learn: LearnSettings,
    /// How the talker's clock is fitted.
    pub fit: FitSettings,
    /// How it is played.
    pub play: PlaySettings,
    pub hold: HoldSettings,
    /// The fixed room on top of the delay, ns.
    pub safety_ns: i64,
    /// A gap is covered by the codec's concealment for this long, ms; 0: never.
    pub conceal_ms: u32,
    /// A packet that missed its time by no more than this, ns, keeps its place (what is
    /// left of it is heard). One that missed it by more, or a second in a row, is taken as
    /// a new talk.
    pub miss_ns: i64,
    /// A packet that comes earlier than the talker can have spoken it by more than this,
    /// ns, was held on the way.
    pub early_ns: i64,
    /// This long after the last such packet, ns, the link is taken as steady again. (What
    /// it was held for is learned before that, as soon as it is known.)
    pub settle_ns: i64,
    /// A wait on the way longer than this, ns, is a dead link, and teaches nothing about
    /// how late packets come.
    pub dead_ns: i64,
    pub backlog: Backlog,
    /// How far ahead of its time sound is decoded, ms. (What waits beyond it stays
    /// coded.)
    pub ahead_ms: u32,
}

impl TalkSettings {
    /// A handset: a reliable link that may be dead for a while; all that was said is
    /// heard, and caught up on gently.
    pub fn handset(limits: (u32, u32)) -> Self {
        Self {
            limits,
            ring_ms: 2_000,
            learn: LearnSettings::default(),
            fit: FitSettings {
                most_ppm: 300.0,
                // (A phone's packets come by the network's leave, not a card's.)
                break_ns: 60 * MS,
                ..FitSettings::default()
            },
            play: PlaySettings {
                // One 20 ms packet, half of it at full height.
                conceal: ConcealSettings {
                    conceal_ms: 20.0,
                    ..ConcealSettings::default()
                },
                // A hundredth faster or slower: not heard in speech.
                ease_ns_per_s: 10 * MS,
                most_drift_ppm: 150.0,
                ..PlaySettings::default()
            },
            hold: HoldSettings {
                fall_ns_per_s: 5 * MS,
                // (Nor is any of it left out for a delay that turned out not to be needed: that
                // is caught up on as well.)
                leave_from_ns: i64::MAX,
                ..HoldSettings::default()
            },
            safety_ns: 300_000,
            conceal_ms: CONCEAL_MS,
            miss_ns: 60 * MS,
            early_ns: MS,
            settle_ns: 500 * MS,
            dead_ns: i64::from(IDLE_MS) * MS,
            backlog: Backlog {
                max_wait_ms: HANDSET_MAX_WAIT_MS,
                splice_ms: HANDSET_SPLICE_EXCESS_MS,
                hard_ms: None,
            },
            ahead_ms: 400,
        }
    }

    /// A live desk input: late sound is worse than a gap.
    pub fn desk(limits: (u32, u32)) -> Self {
        let handset = Self::handset(limits);
        Self {
            play: PlaySettings {
                most_ease_ns: i64::from(DESK_HARD_EXCESS_MS) * MS / 2,
                ..handset.play
            },
            hold: HoldSettings {
                leave_from_ns: HoldSettings::default().leave_from_ns,
                ..handset.hold
            },
            backlog: Backlog {
                max_wait_ms: DESK_MAX_WAIT_MS,
                splice_ms: DESK_SPLICE_EXCESS_MS,
                hard_ms: Some(DESK_HARD_EXCESS_MS),
            },
            ..handset
        }
    }

    /// `learn` with the channel's limits, none above what the ring holds.
    fn learning(&self) -> LearnSettings {
        let most = self.limits.1.max(self.limits.0).clamp(1, self.ring_ms);
        LearnSettings {
            first_ns: i64::from(self.limits.0.min(most)) * MS,
            wait: NetWait::Ceiling(i64::from(most) * MS),
            ..self.learn
        }
    }
}

/// What decodes a talker's packets: Opus ([`Decoder`]), or a test's own.
pub trait Decode {
    /// How many samples `packet` holds; `None` for one that is none.
    fn samples(&self, packet: &[u8]) -> Option<usize>;

    /// A frame into `out` (a list for each channel, replaced): `packet` decoded; with
    /// `fec`, the frame before it rebuilt from it; without a packet, `samples` made up
    /// from what came before. Whether it could.
    fn decode(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
        out: &mut [Vec<f32>],
    ) -> bool;
}

impl Decode for Decoder {
    fn samples(&self, packet: &[u8]) -> Option<usize> {
        packet_samples(packet)
    }

    fn decode(
        &mut self,
        packet: Option<&[u8]>,
        fec: bool,
        samples: usize,
        out: &mut [Vec<f32>],
    ) -> bool {
        match out {
            [one] => {
                one.resize(samples, 0.0);
                self.decode_mono_quiet(packet, fec, one)
            }
            [l, r] => self.decode_stereo_quiet(packet, fec, samples, l, r) && l.len() == samples,
            _ => false,
        }
    }
}

/// What the receiving side tells the playing side, all of one moment.
#[derive(Debug, Clone, Copy)]
struct Told {
    /// At this time the ring's sample `place` arrives, as the fit has it, and the
    /// talker's clock runs `ppm` slow.
    at: Ns,
    place: f64,
    ppm: f64,
    /// What the path up to the ring needs.
    needs: Delay,
    /// How far what is written now lies behind live.
    behind_ns: i64,
    /// How often what is allowed for the network was set anew, or the talker's beginning
    /// turned out to have made it be waited for too long ([`Learned::start_over`]).
    waits: u64,
}

impl Told {
    /// The place on the ring's count that belongs to `time`.
    fn place_at(&self, time: Ns) -> f64 {
        let period = 1e9 / f64::from(RATE) * (1.0 + self.ppm * 1e-6);
        self.place + (time - self.at) as f64 / period
    }
}

/// What the two sides share.
#[derive(Default)]
struct Shared {
    /// Held for a copy only. The playing side never waits for it.
    told: Mutex<Option<Told>>,
    /// By how much the delay played is longer than the delay wanted, ns.
    over_ns: AtomicI64,
}

/// The two ends of one talker, of `channels` channels (1 or 2) as `decoder` gives them,
/// played at `out_rate`. `None` if that cannot be made.
///
/// Takes memory: not on a sound thread.
pub fn talk<D: Decode>(
    decoder: D,
    channels: usize,
    out_rate: u32,
    settings: TalkSettings,
) -> Option<(TalkIn<D>, TalkOut)> {
    if !(1..=2).contains(&channels) {
        return None;
    }
    // Room for the longest delay (with what the card and the converter add), and for what
    // is decoded ahead.
    let room = ms_samples(settings.ring_ms.saturating_add(settings.ahead_ms)) + ms_samples(300);
    let (writers, readers): (Vec<_>, Vec<_>) = (0..channels).map(|_| ring(room as usize)).unzip();
    let shared = Arc::new(Shared::default());
    let newest = readers.first()?.clone();
    let player = Player::new(Edge::Foreign, RATE, out_rate, readers, settings.play)?;
    let mut learned = Learned::new(settings.learning());
    let need = learned.need(0);
    let empty = || {
        (0..channels)
            .map(|_| Vec::with_capacity(DEFAULT_UNIT as usize))
            .collect::<Vec<Vec<f32>>>()
    };
    let into = TalkIn {
        settings,
        decoder,
        writers,
        shared: shared.clone(),
        fit: Fit::new(RATE, settings.fit),
        learned,
        need,
        waits: 0,
        next: None,
        seen: 0,
        unit: i64::from(DEFAULT_UNIT),
        count: 0,
        write_at: 0,
        queued: 0,
        advance: 0,
        unfilled: 0,
        made: 0,
        made_up: ms_samples(settings.conceal_ms),
        waiting: VecDeque::new(),
        missed: false,
        shifted: 0,
        recovered: 0,
        stood: 0,
        still: None,
        unsettled: None,
        ended: false,
        pcm: empty(),
        last: empty(),
        skipped: 0,
        since_splice: SPLICE_EVERY,
        counters: Counters::default(),
    };
    let out = TalkOut {
        shared,
        player,
        held: Held::new(settings.hold),
        newest,
        told: None,
        waits: 0,
        stated: Delay::none(),
        behind_ns: 0,
    };
    Some((into, out))
}

/// A packet not yet decoded, and what lies before it.
struct Waiting {
    seq: u64,
    packet: Vec<u8>,
    len: i64,
    /// Samples of the ring left between the packet before and this one.
    hole: i64,
    /// Packets missing there, of `unit` samples each: the ones right before this one.
    missing: i64,
    unit: i64,
    /// The hole is just what those packets would fill: one of them that still comes in time
    /// has its place there.
    exact: bool,
}

/// Where a talker's packets arrive. See the module's text.
pub struct TalkIn<D> {
    settings: TalkSettings,
    decoder: D,
    writers: Vec<Writer>,
    shared: Arc<Shared>,
    /// The talker's count against time: the end of each packet, when it came.
    fit: Fit,
    learned: Learned,
    /// What is allowed for the network, as last told.
    need: i64,
    /// [`Told::waits`].
    waits: u64,
    /// The packet number expected next, and which of the 64 before it came (the lowest
    /// bit: the last).
    next: Option<u64>,
    seen: u64,
    /// The packets' length, samples.
    unit: i64,
    /// The talker's count of the next packet's first sample.
    count: i64,
    /// The ring's count of the next sample written, and the samples (holes too) of the
    /// packets that wait to be decoded.
    write_at: i64,
    queued: i64,
    /// How far the ring's count is ahead of the talker's where nothing waits.
    advance: i64,
    /// What was allowed for the network in the middle of a wait, before what the link held
    /// was all here: so many samples of it that no waiting sound has filled yet.
    unfilled: i64,
    /// Samples made up past the end of all that came (nothing waits then): the frames whose
    /// time came before their packets.
    made: i64,
    /// Samples the codec made up in a row. (At the most until a packet was decoded: before
    /// that it has nothing to go on.)
    made_up: i64,
    waiting: VecDeque<Waiting>,
    /// The last packet missed its time.
    missed: bool,
    /// How far the count was last moved on for a pause, and how much of that packets that
    /// came early have taken back, samples.
    shifted: i64,
    recovered: i64,
    /// For how much of that pause this program stood still, ns, and when it did
    /// ([`TalkIn::excused_by`]).
    stood: i64,
    still: Option<Arc<Still>>,
    /// When the count was last moved.
    unsettled: Option<Ns>,
    /// A replay ended: the next packet may start the numbers again.
    ended: bool,
    pcm: Vec<Vec<f32>>,
    /// The last packet written, for two to be made one.
    last: Vec<Vec<f32>>,
    skipped: usize,
    since_splice: u32,
    counters: Counters,
}

impl<D: Decode> TalkIn<D> {
    /// `still` is told of each call of the card that plays this talker ([`out::Speaker::still`]):
    /// what a packet is late by because this program stood still is not learned as the
    /// network's.
    pub fn excused_by(&mut self, still: Arc<Still>) {
        self.still = Some(still);
    }

    /// For how much of the `late` ns by which something is late at `now` this program stood
    /// still.
    fn stood_still(&self, late: i64, now: Ns) -> i64 {
        match &self.still {
            Some(still) if late > 0 => still.within(now - Ns::from(late), now),
            _ => 0,
        }
    }

    /// A packet came at `now`. It is decoded here, unless one before it is missing or it
    /// lies too far ahead ([`TalkIn::next_look`]). Not for a sound thread.
    pub fn arrived(&mut self, seq: u32, packet: Vec<u8>, now: Ns) {
        let Some(len) = self.decoder.samples(&packet).map(|n| n as i64) else {
            self.counters.dropped += 1;
            return;
        };
        // Its number, and how many are missing before it.
        let most = ms_samples(self.settings.backlog.max_wait_ms);
        let far = (most / self.unit).max(1) as u64;
        let mut s = SeqExtend::extend(seq, self.next);
        let mut lost = 0;
        let mut fresh = self.next.is_none() || self.ended;
        if let Some(next) = self.next
            && !fresh
        {
            if s >= next {
                fresh = s - next > far;
                lost = (s - next) as i64;
            } else if self.fills(s, &packet, len, now) {
                self.tick(now);
                return;
            } else if next - s > far || self.ran_dry(now) {
                fresh = true;
            } else {
                let back = next - 1 - s;
                if back < 64 && (self.seen >> back) & 1 == 1 {
                    self.counters.duplicates += 1;
                } else {
                    self.counters.late += 1;
                }
                return;
            }
        }
        if fresh {
            // Numbers that start again: the sound goes on after what is here.
            s = SeqExtend::extend(seq, None);
            (self.seen, lost, self.ended) = (0, 0, false);
        }
        self.next = Some(s + 1);
        self.seen = self.seen.checked_shl(lost as u32 + 1).unwrap_or(0) | 1;
        self.counters.packets += 1;
        self.counters.lost += lost as u64;
        let unit = std::mem::replace(&mut self.unit, len);

        let nominal = self.count + lost * unit;
        let first = self.place(nominal, len, fresh, now);
        self.fit.note(first + len, now);

        if !fresh && self.made > lost * unit && first == nominal {
            // Its time has passed, and the codec stood in for it. (If it was longer than
            // that, the rest stays empty.)
            self.counters.late += 1;
            let left = lost * unit + len - self.made;
            self.count = first + len;
            self.write_at += left.max(0);
            self.made = (-left).max(0);
            self.tick(now);
            return;
        }

        // Where the ring goes on: as far as the talker's count did, less what waits (a
        // gap is time to catch up in). Of a gap, one packet's length stays: the join.
        let least = if lost > 0 { unit } else { 0 };
        let whole = (first - self.count - self.behind()).max(least);
        // (The first of the missing ones may be made up already.)
        let hole = (whole - self.made).max(0);
        let known = (lost - self.made / unit).max(0);
        self.made = 0;
        self.count = first + len;
        self.queued += hole + len;
        self.waiting.push_back(Waiting {
            seq: s,
            packet,
            len,
            hole,
            missing: known.min(hole / unit),
            unit,
            exact: hole == known * unit,
        });
        while self.queued > most
            && self.waiting.len() > 1
            && let Some(old) = self.waiting.pop_front()
        {
            self.queued -= old.hole + old.len;
            self.counters.dropped += 1;
        }
        self.tick(now);
    }

    /// Whether packet `s`, `len` samples, is one that another waits for: then it has its
    /// place before that one.
    fn fills(&mut self, s: u64, packet: &[u8], len: i64, now: Ns) -> bool {
        // The ring's count at the end of each packet that waits, up to that one.
        let mut end = self.write_at;
        let mut found = None;
        for (i, w) in self.waiting.iter().enumerate() {
            let first = w.seq - w.missing as u64;
            if w.exact && len == w.unit && (first..w.seq).contains(&s) {
                found = Some((i, (s - first) as i64));
                break;
            }
            end += w.hole + w.len;
        }
        let Some((i, before)) = found else {
            return false;
        };
        let Some(w) = self.waiting.get_mut(i) else {
            return false;
        };
        let hole = before * w.unit;
        w.missing -= before + 1;
        w.hole -= hole + len;
        let unit = w.unit;
        self.waiting.insert(
            i,
            Waiting {
                seq: s,
                packet: packet.to_vec(),
                len,
                hole,
                missing: before,
                unit,
                exact: true,
            },
        );
        if let Some(back) = self.next.and_then(|next| (next - 1).checked_sub(s))
            && back < 64
        {
            self.seen |= 1 << back;
        }
        self.counters.packets += 1;
        self.counters.lost = self.counters.lost.saturating_sub(1);
        // How late it was: more may be allowed for the next one like it.
        end += hole + len;
        let place = self.count - (self.write_at + self.queued - end);
        if self.behind() <= 0
            && let Some(due) = self.fit.time_of(place as f64)
        {
            let late = (now - due).clamp(0, Ns::from(i64::MAX)) as i64;
            if late <= self.need + self.settings.miss_ns {
                self.learned.note(late - self.stood_still(late, now), now);
            }
        }
        true
    }

    /// Where on the talker's count the packet of `len` samples that arrived at `now` begins:
    /// at `first`, unless the talk paused or the link held it.
    fn place(&mut self, first: i64, len: i64, fresh: bool, now: Ns) -> i64 {
        let Some(due) = self.fit.time_of((first + len) as f64) else {
            // The very first.
            self.unsettled = Some(now);
            return first;
        };
        let late = (now - due).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        if late < -self.settings.early_ns {
            // Spoken before it was counted: the count moved on for a pause that was none.
            let by = nearest(-Ns::from(late));
            self.recovered += by.min(self.shifted - self.recovered);
            if self.shifted - self.recovered < len {
                // As good as all of it was a wait on the way. That is known now: a link
                // that is held again and again gives no calm to find it out in.
                self.learn_wait(now);
            }
            self.unsettled = Some(now);
            self.missed = false;
            return first - by;
        }
        let late = late.max(0);
        let over = self.shared.over_ns.load(Ordering::Relaxed).max(0);
        let allowed = self.need + over + self.settings.safety_ns;
        let missed = late > allowed;
        if fresh || late > allowed + self.settings.miss_ns || (missed && self.missed) {
            let by = nearest(Ns::from(late));
            self.end_wait(now);
            self.shifted = by;
            self.stood = self.stood_still(late, now);
            self.unsettled = Some(now);
            self.missed = false;
            return first + by;
        }
        self.missed = missed;
        self.counters.stalls += u64::from(missed);
        self.learned.note(late - self.stood_still(late, now), now);
        first
    }

    /// Whether all that came has been played.
    fn ran_dry(&self, now: Ns) -> bool {
        let Some(live) = self.live(now) else {
            return true;
        };
        let end = self.write_at - self.made;
        self.waiting.is_empty() && live - samples_up(self.need, RATE) - self.unit >= end
    }

    /// The place on the ring's count that arrives at `now`, with nothing waiting.
    fn live(&self, now: Ns) -> Option<i64> {
        Some(self.fit.frame_at(now)?.floor() as i64 + self.advance)
    }

    /// How far the newest sound lies behind live, samples.
    fn behind(&self) -> i64 {
        self.write_at - self.made + self.queued - self.count - self.advance
    }

    /// The same in nanoseconds: 0 but for a while after a link was dead.
    pub fn behind_ns(&self) -> i64 {
        length_ns(self.behind().max(0), RATE)
    }

    /// Whether packets wait to be decoded.
    pub fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// How many samples of time are left, with `live` arriving now, until a frame that ends at
    /// the ring's count `end` must be there to be played.
    fn left(&self, end: i64, live: i64) -> i64 {
        let over = self.shared.over_ns.load(Ordering::Relaxed);
        let delay = (self.need + over + self.settings.safety_ns).max(0);
        end + samples_up(delay, RATE) - ROUNDING - live
    }

    /// Whether the codec may make up another `unit` samples.
    fn may_make_up(&self, unit: i64) -> bool {
        self.made_up + unit <= ms_samples(self.settings.conceal_ms)
    }

    /// Whether the frame after all that came is made up if its packet is not here in time.
    fn stands_in(&self) -> bool {
        self.waiting.is_empty() && self.next.is_some() && !self.ended && self.may_make_up(self.unit)
    }

    /// How long from `now`, ns, until [`TalkIn::tick`] is wanted if no packet comes before;
    /// `None`: not at all.
    pub fn next_look(&self, now: Ns) -> Option<i64> {
        let live = self.live(now)?;
        let until = live + ms_samples(self.settings.ahead_ms);
        let left = match self.waiting.front() {
            Some(w) if w.missing > 0 && w.exact => self.left(self.write_at + w.unit, live),
            Some(w) if w.missing > 0 => self.write_at + w.unit - until,
            Some(w) => self.write_at + w.hole + w.len - until,
            None if self.stands_in() => self.left(self.write_at + self.unit, live),
            None => return None,
        };
        Some(length_ns(left.max(0), RATE))
    }

    /// Decodes what is near enough to its time by now, and makes up what is missing at its
    /// time.
    pub fn tick(&mut self, now: Ns) {
        let Some(live) = self.live(now) else {
            return;
        };
        let until = live + ms_samples(self.settings.ahead_ms);
        while let Some(w) = self.waiting.front() {
            if w.missing > 0 {
                let end = self.write_at + w.unit;
                let wait = if w.exact {
                    self.left(end, live) > 0
                } else {
                    end > until
                };
                if wait {
                    break;
                }
                self.cover();
            } else if self.write_at + w.hole + w.len > until {
                break;
            } else if let Some(w) = self.waiting.pop_front() {
                self.write(&w, live);
            }
        }
        while self.stands_in() && self.left(self.write_at + self.unit, live) <= 0 {
            let unit = self.unit;
            self.make_up(unit);
            self.write_at += unit;
            self.made += unit;
        }
        self.settle(now);
        self.tell(now);
    }

    /// `unit` samples made up from what was heard before, where the ring goes on. (Its count
    /// is the caller's to move.)
    fn make_up(&mut self, unit: i64) {
        self.last.iter_mut().for_each(Vec::clear);
        self.made_up += unit;
        if self
            .decoder
            .decode(None, false, unit as usize, &mut self.pcm)
        {
            put(&mut self.writers, self.write_at, &self.pcm);
        }
    }

    /// The first packet missing before the one that waits longest is given up on: made up by
    /// the codec, or if it is the last one missing there, rebuilt from the one that waits.
    fn cover(&mut self) {
        let Some(w) = self.waiting.front_mut() else {
            return;
        };
        let unit = w.unit;
        w.missing -= 1;
        let last = w.missing <= 0;
        let by = if last { w.hole } else { unit };
        w.hole -= by;
        if last {
            self.last.iter_mut().for_each(Vec::clear);
            if self
                .decoder
                .decode(Some(&w.packet), true, unit as usize, &mut self.pcm)
            {
                put(&mut self.writers, self.write_at + by - unit, &self.pcm);
            }
        } else if self.may_make_up(unit) {
            self.make_up(unit);
        }
        self.write_at += by;
        self.queued -= by;
    }

    /// One packet into the ring, after what is left empty before it.
    fn write(&mut self, w: &Waiting, live: i64) {
        let behind = self.behind();
        self.queued -= w.hole + w.len;
        let (at, len) = (self.write_at + w.hole, w.len as usize);
        self.write_at = at + w.len;
        if !self
            .decoder
            .decode(Some(&w.packet), false, len, &mut self.pcm)
        {
            // Its place stays empty.
            self.counters.lost += 1;
            self.last.iter_mut().for_each(Vec::clear);
            return;
        }
        if w.hole == 0 && behind >= w.len && self.skipped < SKIP_MAX && rms(&self.pcm) < SILENT_RMS
        {
            self.skipped += 1;
            self.made_up = 0;
            self.write_at = at;
            return;
        }
        self.skipped = 0;
        self.made_up = 0;
        self.since_splice = self.since_splice.saturating_add(1);
        let before = at - w.len;
        // (Only where no reader has been: it is behind what arrives now.)
        if w.hole == 0
            && behind >= ms_samples(self.settings.backlog.splice_ms).max(w.len)
            && self.since_splice >= SPLICE_EVERY
            && before >= live
            && self.last.iter().all(|l| l.len() == len)
        {
            for (last, new) in self.last.iter_mut().zip(&self.pcm) {
                crossfade(last, new);
            }
            put(&mut self.writers, before, &self.last);
            self.write_at = at;
            self.since_splice = 0;
            return;
        }
        put(&mut self.writers, at, &self.pcm);
        std::mem::swap(&mut self.pcm, &mut self.last);
    }

    /// What is done once packets come steadily again.
    fn settle(&mut self, now: Ns) {
        let behind = self.behind();
        let hard = self.settings.backlog.hard_ms.map(ms_samples);
        if behind > 0 && hard.is_some_and(|hard| behind >= hard) {
            self.advance += behind;
        }
        let settle = Ns::from(self.settings.settle_ns);
        if self.unsettled.is_none_or(|at| now - at < settle) {
            return;
        }
        self.unsettled = None;
        self.end_wait(now);
        // Less than a packet cannot be left out: the playing end moves up slowly.
        let behind = self.behind();
        if behind > 0 && behind < self.unit {
            self.advance += behind;
        }
    }

    /// What packets that came early have shown to be a wait on the way is lateness, unless
    /// the link was dead, and but for the time in which this program stood still.
    fn learn_wait(&mut self, now: Ns) {
        let wait = length_ns(self.recovered, RATE) - self.stood;
        if wait > 0 && wait <= self.settings.dead_ns {
            self.learned.note(wait, now);
        }
    }

    /// No more is found out about the last time the count was moved on: packets come
    /// steadily again, or it is moved on once more.
    fn end_wait(&mut self, now: Ns) {
        self.learn_wait(now);
        self.counters.stalls += u64::from(self.recovered >= self.unit);
        (self.shifted, self.recovered, self.stood) = (0, 0, 0);
    }

    /// Whether packets come later, again and again, than the most that is allowed for the
    /// network ([`TalkSettings::limits`]): then the delay stays at that most, and what
    /// comes later is not covered by it. `false` too in a talker's first seconds.
    pub fn at_most(&self) -> bool {
        let Some(most) = self.learned.settings().wait.most_ns() else {
            return false;
        };
        self.learned.learned().is_some_and(|l| l.late_ns > most)
    }

    /// Tells the playing side how things stand.
    fn tell(&mut self, now: Ns) {
        let need = self.learned.need(now);
        self.waits += u64::from(self.learned.start_over());
        if need > self.need {
            // More is allowed for the network from here on: what waits is part of it, so
            // the sound played now goes on where it is.
            // (Packets of the same wait may still come: they fill the rest of it. Left
            // behind live on top of the longer delay, they would be waited for twice.)
            self.unfilled += samples_up(need - self.need, RATE);
        }
        let filled = self.behind().clamp(0, self.unfilled);
        self.advance += filled;
        self.unfilled -= filled;
        if self.unsettled.is_none() {
            self.unfilled = 0;
        }
        self.need = need;
        let Some(place) = self.fit.frame_at(now) else {
            return;
        };
        let told = Told {
            at: now,
            place: place + self.advance as f64,
            ppm: self.fit.ppm(),
            // A packet is sent when its last sample was spoken: its first has waited for
            // that.
            needs: Delay::none()
                .with(Part::Source, length_ns(self.unit, RATE))
                .with(Part::Network, need)
                .with(Part::Safety, self.settings.safety_ns),
            behind_ns: self.behind_ns(),
            waits: self.waits,
        };
        *self
            .shared
            .told
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(told);
    }

    /// A replay's last packet came: the next one may count from 0 again.
    pub fn end(&mut self) {
        self.ended = true;
    }

    /// New limits, ms (a channel's changed): the start and the most. What was learned is
    /// kept.
    pub fn set_limits(&mut self, limits: (u32, u32), now: Ns) {
        if self.settings.limits != limits {
            self.settings.limits = limits;
            self.learned.set(self.settings.learning(), now);
            self.waits += 1;
            self.tell(now);
        }
    }

    /// What came, and what became of it.
    pub fn counters(&self) -> &Counters {
        &self.counters
    }
}

/// The level of a packet's samples.
fn rms(c: &[Vec<f32>]) -> f32 {
    let n = c.iter().map(Vec::len).sum::<usize>().max(1) as f32;
    (c.iter().flatten().map(|v| v * v).sum::<f32>() / n).sqrt()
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

fn put(writers: &mut [Writer], at: i64, pcm: &[Vec<f32>]) {
    for (writer, pcm) in writers.iter_mut().zip(pcm) {
        writer.write(at, pcm);
    }
}

/// What a talker's playing end must know of the block it fills and of the card.
#[derive(Debug, Clone, Copy)]
pub struct Block {
    /// The time of the call, and the time the block's first sample is heard.
    pub now: Ns,
    pub heard: Ns,
    /// The length of all the card asked for at once, ns.
    pub block_ns: i64,
    /// How long the card holds it before it is heard, ns.
    pub output_ns: i64,
    /// How much slower than its nominal rate the card runs, parts in a million.
    pub card_ppm: f64,
}

/// Where a talker is played. Lives on the sound card's thread: takes no memory and never
/// waits.
pub struct TalkOut {
    shared: Arc<Shared>,
    player: Player,
    held: Held,
    /// For how far sound has come.
    newest: Reader,
    told: Option<Told>,
    /// [`Told::waits`] as last played by.
    waits: u64,
    stated: Delay,
    behind_ns: i64,
}

impl TalkOut {
    /// The next block is played at the delay wanted, also if that is much shorter than the one
    /// played ([`Player::at_once`]).
    pub fn at_once(&mut self) {
        self.player.at_once();
    }

    /// Lets go of the delay that is held: the next block goes towards what is wanted then, and
    /// the sound goes on. For when what was wanted before turned out to be wrong.
    pub fn hold_anew(&mut self) {
        self.held.begin_anew();
    }

    /// Fills a block, `out[c]` for channel `c`. `false`: there is nothing to play (`out` is
    /// left as it is).
    pub fn play<O: AsMut<[f32]>>(&mut self, block: &Block, out: &mut [O]) -> bool {
        // (Being told something this moment: what was told before still holds.)
        match self.shared.told.try_lock() {
            Ok(told) => self.told = *told,
            Err(TryLockError::Poisoned(told)) => self.told = *told.into_inner(),
            Err(TryLockError::WouldBlock) => {}
        }
        let (Some(told), Some(newest)) = (self.told, self.newest.newest()) else {
            return false;
        };
        let wanted = told
            .needs
            .with(Part::Converter, self.player.look_ahead_ns())
            .with(Part::Block, block.block_ns)
            .with(Part::Output, block.output_ns);
        self.stated = wanted;
        self.behind_ns = told.behind_ns;
        if std::mem::replace(&mut self.waits, told.waits) != told.waits {
            self.held.not_needed();
        }
        if self.player.paused() {
            // (Between two talks: what was held is let go of.)
            self.held.begin_anew();
        }
        let delay = self.held.follow(wanted.total_ns(), block.now);
        let heard = told.place_at(block.heard);
        let whole = heard.floor();
        if whole as i64 - samples_up(delay, RATE) - newest > i64::from(RATE) {
            // Quiet for a second: no work for a talker who says nothing. (The first block
            // after it finds its place at once.)
            self.shared.over_ns.store(0, Ordering::Relaxed);
            return false;
        }
        if self.held.leaves(self.player.delay_ns(), delay, block.now) {
            self.player.at_once();
        }
        self.player.set_drift(block.card_ppm - told.ppm);
        self.player
            .play(Position::new(whole as i64, heard - whole), delay, out);
        self.shared.over_ns.store(
            self.player.delay_ns() - wanted.total_ns(),
            Ordering::Relaxed,
        );
        true
    }

    /// The whole delay wanted at the last block, part by part, from the moment a sample
    /// was spoken (and the least time a packet takes to come, which nobody can tell from
    /// its arrival) to the moment it is heard. Sound that waits behind live is in the
    /// source's part.
    pub fn stated(&self) -> Delay {
        self.stated.with(Part::Source, self.behind_ns)
    }

    /// The delay that was played at the start of the last block, counted the same way, ns.
    pub fn delay_ns(&self) -> i64 {
        self.player.delay_ns() + self.behind_ns
    }

    /// The playing end itself, for its counts.
    pub fn player(&self) -> &Player {
        &self.player
    }
}
