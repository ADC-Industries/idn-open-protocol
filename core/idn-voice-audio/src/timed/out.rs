//! The speaker: every talker at its own delay, added together, and the engine's last
//! stage behind them.
//!
//! The card is only known by its calls: how many samples it has asked for, and when. Its
//! clock is fitted from them (`idn_sound::fit`), so a call that comes late moves nothing.
//! Lives on the sound card's thread: after it is made it takes no memory and never waits.
//!
//! Where a card ran empty (the program stood still, or the machine was busy), its samples are
//! heard that much later from then on. The talkers go back to their delays at once, with a
//! cross-fade: gone back to slowly, the next time would come on top. And what came in while
//! the card did not ask is not taken for late on its way ([`Speaker::still`]).

use super::{Block, TalkOut};
use idn_sound::delay::{Delay, Part};
use idn_sound::fit::{Fit, FitSettings};
use idn_sound::last::{Last, LastSettings, LastStats};
use idn_sound::still::Still;
use idn_sound::time::{Ns, length_ns};
use std::sync::Arc;

/// How many samples are worked out at a time.
const PIECE: usize = 480;

/// How a speaker works.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeakerSettings {
    /// How the card's clock is fitted.
    pub fit: FitSettings,
    /// The gain, the peak control and the dither at the end.
    pub last: LastSettings,
    /// A card that has not asked for this long, ns, was stopped: it is fitted afresh.
    pub stopped_ns: i64,
    /// Room for this many talkers.
    pub talkers: usize,
}

impl Default for SpeakerSettings {
    fn default() -> Self {
        Self {
            fit: FitSettings::default(),
            last: LastSettings::default(),
            stopped_ns: 200_000_000,
            talkers: 32,
        }
    }
}

struct Slot<K> {
    key: K,
    out: TalkOut,
    /// The gain wanted, and the gain now.
    gain: f32,
    now: f32,
}

/// The talkers of one sound card, each known by a key.
pub struct Speaker<K> {
    settings: SpeakerSettings,
    rate: u32,
    fit: Fit,
    /// How often the fit had moved its line at once, as last seen here.
    steps: u64,
    /// How often it had found it too late, the same.
    sooner: u64,
    /// When the card's thread stood still.
    still: Arc<Still>,
    /// The samples the card has asked for, and how many of them since it was fitted.
    frames: i64,
    since: i64,
    slots: Vec<Slot<K>>,
    /// One talker's piece.
    rows: Vec<Vec<f32>>,
    last: Last,
}

impl<K: Copy + PartialEq> Speaker<K> {
    /// For a card of `channels` channels (1 or 2) at `rate`. Its talkers must have as many
    /// channels and be made for that rate ([`super::talk`]).
    pub fn new(channels: usize, rate: u32, settings: SpeakerSettings) -> Self {
        Self {
            settings,
            rate,
            fit: Fit::new(rate, settings.fit),
            steps: 0,
            sooner: 0,
            still: Arc::default(),
            frames: 0,
            since: 0,
            slots: Vec::with_capacity(settings.talkers),
            rows: vec![vec![0.0; PIECE]; channels.clamp(1, 2)],
            last: Last::new(rate, channels.clamp(1, 2), settings.last),
        }
    }

    /// Another talker, at `gain`. Gives it back if there is no room for it.
    pub fn add(&mut self, key: K, out: TalkOut, gain: f32) -> Option<TalkOut> {
        if self.slots.len() == self.slots.capacity() {
            return Some(out);
        }
        self.slots.push(Slot {
            key,
            out,
            gain,
            now: gain,
        });
        None
    }

    /// A talker that is no longer played, for the caller to free where that may take time.
    pub fn remove(&mut self, key: K) -> Option<TalkOut> {
        let at = self.slots.iter().position(|s| s.key == key)?;
        Some(self.slots.swap_remove(at).out)
    }

    /// The gain of the talkers `which` says, from here on.
    pub fn set_gain(&mut self, gain: f32, which: impl Fn(&K) -> bool) {
        for s in self.slots.iter_mut().filter(|s| which(&s.key)) {
            s.gain = gain;
        }
    }

    /// When the card's thread stood still, by its calls ([`Speaker::pull`]): for each talker
    /// ([`TalkIn::excused_by`](super::TalkIn::excused_by)).
    pub fn still(&self) -> Arc<Still> {
        self.still.clone()
    }

    /// The card said that it lost samples (it ran empty): at its next call each talker goes
    /// back to its delay at once. Not told, it is found out within a second or two.
    pub fn card_fault(&mut self) {
        self.fit.lost_frames();
    }

    /// The card asked for `samples` that were filled in some other way.
    pub fn passed(&mut self, samples: u64) {
        self.frames += samples as i64;
        self.since += samples as i64;
    }

    /// Fills a block for the card, `out[c]` for channel `c`. `now` is the time of the call,
    /// and `latency_ns` how long after it the first sample is heard, as far as is known.
    pub fn pull<O: AsMut<[f32]>>(&mut self, out: &mut [O], now: Ns, latency_ns: i64) {
        let len = out.iter_mut().map(|o| o.as_mut().len()).min().unwrap_or(0);
        for o in out.iter_mut() {
            o.as_mut().fill(0.0);
        }
        if len == 0 {
            return;
        }
        let latency = latency_ns.max(0);
        let at = now + Ns::from(latency);
        let block_ns = length_ns(len as i64, self.rate);
        self.still.called(now, latency.saturating_add(block_ns));
        let stopped = Ns::from(self.settings.stopped_ns);
        let stopped = self
            .fit
            .time_of(self.frames as f64)
            .is_some_and(|t| at - t > stopped);
        if stopped {
            self.fit.reset();
            self.since = 0;
        }
        self.fit.note(self.frames, at);
        let steps = self.fit.steps();
        if std::mem::replace(&mut self.steps, steps) != steps || stopped {
            // The card's samples are heard at another time than was thought.
            for s in &mut self.slots {
                s.out.at_once();
            }
        }
        let sooner = self.fit.sooner();
        if std::mem::replace(&mut self.sooner, sooner) != sooner {
            // (The clock was set back, and until this was found the card seemed to hold its
            // sound for longer than it does.)
            for s in &mut self.slots {
                s.out.hold_anew();
            }
        }
        let second = i64::from(self.rate);
        if (second..second + len as i64).contains(&self.since) {
            // A card's first second is not like the rest: the fit lets go of it.
            self.fit.forget();
        }
        // The first calls only tell the time.
        let quiet = self.since < second / 20;
        let begin = self.fit.time_of(self.frames as f64).unwrap_or(at);
        let mut block = Block {
            now,
            heard: begin,
            block_ns,
            output_ns: (begin - now).clamp(0, Ns::from(latency)) as i64,
            card_ppm: self.fit.ppm(),
        };
        let mut from = 0;
        while from < len && !quiet {
            let n = PIECE.min(len - from);
            let frame = self.frames + from as i64;
            block.heard = self.fit.time_of(frame as f64).unwrap_or(at);
            for row in &mut self.rows {
                // (Within the room it was made with.)
                row.resize(n, 0.0);
            }
            for s in &mut self.slots {
                let (gain, step) = (s.now, (s.gain - s.now) / n as f32);
                s.now = s.gain;
                if !s.out.play(&block, &mut self.rows) {
                    continue;
                }
                for (o, row) in out.iter_mut().zip(&self.rows) {
                    let piece = &mut o.as_mut()[from..from + n];
                    for (i, (o, x)) in piece.iter_mut().zip(row).enumerate() {
                        *o += x * (gain + step * (i + 1) as f32);
                    }
                }
            }
            from += n;
        }
        self.passed(len as u64);
        self.last.process(out);
    }

    /// Each talker's delay: the whole of it as it is wanted, part by part, and as it was
    /// played at the last block, ns.
    pub fn delays(&self) -> impl Iterator<Item = (K, Delay, i64)> + '_ {
        let last = self.last.delay_ns();
        self.slots.iter().map(move |s| {
            let stated = s.out.stated().with(Part::Processing, last);
            (s.key, stated, s.out.delay_ns() + last)
        })
    }

    /// A talker's playing end, for its counts.
    pub fn talker(&self, key: K) -> Option<&TalkOut> {
        self.slots.iter().find(|s| s.key == key).map(|s| &s.out)
    }

    /// What the last stage had to do.
    pub fn last(&self) -> LastStats {
        self.last.stats()
    }
}
