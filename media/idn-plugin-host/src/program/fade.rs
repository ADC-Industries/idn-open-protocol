//! A plugin's place on its chain's audio thread, and how its sound comes in and goes out
//! while the chain plays: over [`MIX`], never from one sample to the next.
//!
//! A plugin with latency gives its sound later than the sound that passes it, so the two
//! are lined up before one is mixed into the other: the passing sound goes through a delay
//! as long as the plugin's latency. It joins in three steps: the delay (and the plugin)
//! fills while the sound passes as before; the passing sound moves onto its delay, over
//! [`SHIFT`]; the plugin's sound is mixed in. It leaves the other way round: the delay
//! fills while the plugin plays, its sound is mixed out, and the sound moves off the delay.
//! With no latency there is no delay, only the mix. Once in or out, nothing extra is kept
//! or computed.

use super::cost::Cost;
use super::{Dry, Processor};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// How long the plugin's sound and the passing one take to change places.
const MIX: Duration = Duration::from_millis(20);
/// How long the passing sound takes onto or off its delay (as the desk's own delays do when
/// their length changes).
const SHIFT: Duration = Duration::from_millis(2);

/// Buffers used up, let go of on the main thread.
type Spent = [Vec<Vec<f32>>; 2];

/// Makes a chain's fades, on its main thread: the audio thread allocates and frees nothing.
pub(super) struct Fades {
    channels: usize,
    block: usize,
    rate: f64,
    back: Sender<Spent>,
    spent: Receiver<Spent>,
}

impl Fades {
    /// For a chain of `channels`, `block` samples a block, at `rate`.
    pub(super) fn new(channels: usize, block: usize, rate: f64) -> Fades {
        let (back, spent) = channel();
        Fades {
            channels,
            block,
            rate,
            back,
            spent,
        }
    }

    /// One for a plugin that adds `latency` samples.
    pub(super) fn make(&self, latency: u32) -> Fade {
        self.spent.try_iter().for_each(drop);
        let frames = |d: Duration| ((d.as_secs_f64() * self.rate).round() as usize).max(1);
        // (At most a second, as the desk takes.)
        let latency = (latency as usize).min(self.rate as usize);
        let line = if latency == 0 {
            Vec::new()
        } else {
            vec![vec![0.0; latency]; self.channels]
        };
        Fade {
            latency,
            shift: if latency == 0 { 0 } else { frames(SHIFT) },
            mix: frames(MIX),
            at: 0,
            line,
            passing: vec![Vec::with_capacity(self.block); self.channels],
            back: self.back.clone(),
        }
    }
}

/// One change between a plugin's sound and the passing one, its buffers with it.
pub(super) struct Fade {
    /// The plugin's latency, samples.
    latency: usize,
    /// Samples the move onto (off) the delay takes, and the mix.
    shift: usize,
    mix: usize,
    /// Samples done.
    at: usize,
    /// Each channel's delay, `latency` long; none for a plugin without latency.
    line: Vec<Vec<f32>>,
    /// Each channel's block as it came to the plugin.
    passing: Vec<Vec<f32>>,
    back: Sender<Spent>,
}

impl Fade {
    /// Keeps the block as it came, before the plugin has it.
    fn before(&mut self, io: &[Vec<f32>], frames: usize) {
        for (kept, x) in self.passing.iter_mut().zip(io) {
            kept.clear();
            kept.extend_from_slice(&x[..frames]);
        }
    }

    /// The plugin's block in `io` made what is heard, the plugin coming in (`joins`) or
    /// going out. Whether that was the end of it.
    fn after(&mut self, io: &mut [Vec<f32>], frames: usize, joins: bool) -> bool {
        // How far something that starts at `from` and takes `over` is at `t`.
        let part = |t: usize, from: usize, over: usize| {
            if over == 0 {
                return if t < from { 0.0 } else { 1.0 };
            }
            (t.saturating_sub(from) as f32 / over as f32).min(1.0)
        };
        for (c, (x, now)) in io.iter_mut().zip(&self.passing).enumerate() {
            let mut line = self.line.get_mut(c);
            for (k, (y, &now)) in x[..frames].iter_mut().zip(now).enumerate() {
                let t = self.at + k;
                let late = match line.as_deref_mut() {
                    Some(l) => std::mem::replace(&mut l[t % self.latency], now),
                    None => now,
                };
                // How much of the delay, and of the plugin, is heard.
                let (delayed, wet) = if joins {
                    (
                        part(t, self.latency, self.shift),
                        part(t, self.latency + self.shift, self.mix),
                    )
                } else {
                    (
                        1.0 - part(t, self.latency + self.mix, self.shift),
                        1.0 - part(t, self.latency, self.mix),
                    )
                };
                // (The plugin alone while the delay fills: what is in it isn't sound yet.)
                if wet < 1.0 {
                    let pass = now + (late - now) * delayed;
                    *y = pass + (*y - pass) * wet;
                }
            }
        }
        self.at += frames;
        self.at >= self.latency + self.shift + self.mix
    }

    /// Its buffers back to the main thread.
    fn done(self) {
        let _ = self.back.send([self.line, self.passing]);
    }
}

/// A plugin's place on the audio thread.
pub(super) struct Place {
    plugin: Box<dyn Processor>,
    /// The sound passes it, or will once the fade is over.
    bypass: bool,
    /// Under way toward `bypass`.
    fade: Option<Fade>,
    /// Asked for meanwhile: the other way again, once `fade` is over (turned round in the
    /// middle, the sound would jump).
    next: Option<Fade>,
    /// How long its plugin takes.
    cost: Arc<Cost>,
}

impl Place {
    pub(super) fn new(plugin: Box<dyn Processor>, bypass: bool) -> Place {
        Place {
            plugin,
            bypass,
            fade: None,
            next: None,
            cost: Arc::new(Cost::new()),
        }
    }

    /// Its cost, for who tells it.
    pub(super) fn cost(&self) -> Arc<Cost> {
        self.cost.clone()
    }

    /// The sound passes it from now on (`on`), or goes through it again.
    pub(super) fn bypass(&mut self, on: bool, fade: Fade) {
        // (Where it goes by what was asked last.)
        if on == (self.bypass != self.next.is_some()) {
            return fade.done();
        }
        if self.fade.is_none() {
            self.bypass = on;
            self.fade = Some(fade);
        } else if let Some(next) = self.next.take() {
            // (There and back while one was under way: it ends where it goes.)
            next.done();
            fade.done();
        } else {
            self.next = Some(fade);
        }
    }

    /// Its plugin dropped: the sound passes at once.
    pub(super) fn take(&mut self) {
        self.settle();
        self.plugin = Box::new(Dry);
    }

    /// `plugin` in it, coming in over `fade`; bypassed, the sound goes on passing.
    pub(super) fn put(&mut self, plugin: Box<dyn Processor>, bypass: bool, fade: Fade) {
        self.settle();
        self.plugin = plugin;
        self.bypass = bypass;
        if bypass {
            fade.done();
        } else {
            self.fade = Some(fade);
        }
    }

    /// What is under way ended where it was going.
    fn settle(&mut self) {
        if let Some(f) = self.fade.take() {
            f.done();
        }
        if let Some(f) = self.next.take() {
            f.done();
            self.bypass = !self.bypass;
        }
    }

    /// Whether its plugin is to run.
    pub(super) fn runs(&self) -> bool {
        !self.bypass || self.fade.is_some()
    }

    /// [`Self::process`], for a block that lasts `period`: how long it took is noted.
    pub(super) fn process_timed(&mut self, io: &mut [Vec<f32>], frames: usize, period: Duration) {
        let began = Instant::now();
        self.process(io, frames);
        self.cost.note(began, Instant::now(), period);
    }

    /// A block through its plugin ([`Self::runs`]).
    pub(super) fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let Some(fade) = self.fade.as_mut() else {
            return self.plugin.process(io, frames);
        };
        fade.before(io, frames);
        self.plugin.process(io, frames);
        if fade.after(io, frames, !self.bypass) {
            if let Some(f) = self.fade.take() {
                f.done();
            }
            if let Some(f) = self.next.take() {
                self.bypass = !self.bypass;
                self.fade = Some(f);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48_000.0;
    const BLOCK: usize = 96;

    /// Gives its input `latency` samples later, times `gain`.
    struct Late {
        gain: f32,
        latency: usize,
        held: std::collections::VecDeque<f32>,
    }

    impl Late {
        fn new(gain: f32, latency: usize) -> Late {
            Late {
                gain,
                latency,
                held: vec![0.0; latency].into(),
            }
        }
    }

    impl Processor for Late {
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            for x in &mut io[0][..frames] {
                self.held.push_back(*x);
                *x = self.held.pop_front().unwrap() * self.gain;
            }
            assert_eq!(self.held.len(), self.latency);
        }
    }

    /// Sample `n` of a 440 Hz tone at 0.5.
    fn tone(n: usize) -> f32 {
        (0.5 * (std::f64::consts::TAU * 440.0 * n as f64 / RATE).sin()) as f32
    }

    /// The most a tone of 0.5 changes from one sample to the next.
    fn step() -> f32 {
        (0.5 * std::f64::consts::TAU * 440.0 / RATE) as f32
    }

    /// `blocks` blocks of the tone through `p`, from sample `at` on, onto `out`.
    fn play(p: &mut Place, at: &mut usize, blocks: usize, out: &mut Vec<f32>) {
        for _ in 0..blocks {
            let mut io = vec![(*at..*at + BLOCK).map(tone).collect::<Vec<f32>>()];
            if p.runs() {
                p.process(&mut io, BLOCK);
            }
            *at += BLOCK;
            out.append(&mut io[0]);
        }
    }

    fn largest_step(x: &[f32]) -> f32 {
        x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs()))
    }

    /// A plugin of `latency` put in while the tone plays, bypassed and brought back: no
    /// jump anywhere, the sound its own before, between and after.
    #[expect(clippy::needless_range_loop, reason = "the index is the sample's time")]
    fn in_out_in(latency: usize, gain: f32) {
        let fades = Fades::new(1, BLOCK, RATE);
        let mut p = Place::new(Box::new(Dry), false);
        let (mut at, mut out) = (0, Vec::new());
        let whole = latency / BLOCK + 14;
        play(&mut p, &mut at, 5, &mut out);
        let plugin = Box::new(Late::new(gain, latency));
        p.put(plugin, false, fades.make(latency as u32));
        play(&mut p, &mut at, whole, &mut out);
        assert!(p.fade.is_none(), "over");
        let wet = at;
        play(&mut p, &mut at, 5, &mut out);
        for n in wet..at {
            let want = tone(n - latency) * gain;
            assert!((out[n] - want).abs() < 1e-6, "the plugin alone at {n}");
        }
        p.bypass(true, fades.make(latency as u32));
        play(&mut p, &mut at, whole, &mut out);
        assert!(!p.runs(), "out, and not run any more");
        let dry = at;
        play(&mut p, &mut at, 5, &mut out);
        assert!((dry..at).all(|n| out[n] == tone(n)), "as it came");
        p.bypass(false, fades.make(latency as u32));
        play(&mut p, &mut at, whole, &mut out);
        assert!(p.runs() && p.fade.is_none());
        // The tone's own steps, those of the plugin's gain, and what the fades add: the
        // whole of a sample over the mix (0.02 s), or over the move onto the delay (0.002 s).
        let most = step() * gain.max(1.0)
            + 0.5 * (1.0 - gain).abs() / (0.020 * RATE as f32)
            + if latency > 0 {
                1.0 / (0.002 * RATE as f32)
            } else {
                0.0
            };
        let got = largest_step(&out);
        assert!(got <= most * 1.01, "a step of {got}, the most is {most}");
    }

    /// No jump with a plugin that has no latency, and no delay made for it.
    #[test]
    fn a_plugin_comes_in_and_goes_out_without_a_jump() {
        in_out_in(0, 0.25);
        in_out_in(0, 2.0);
        let f = Fades::new(2, BLOCK, RATE).make(0);
        assert!(f.line.is_empty() && f.shift == 0, "no delay");
    }

    /// The same with latency: shorter than a block, and of several.
    #[test]
    fn a_plugin_with_latency_comes_in_and_goes_out_without_a_jump() {
        in_out_in(37, 0.25);
        in_out_in(1_000, 0.25);
    }

    /// The passing sound is lined up with the plugin's while they are mixed: a plugin that
    /// only delays is mixed with itself, so from the move onto the delay on (until the move
    /// off it) what is heard is exactly the late tone. (Mixed with the sound as it came, the
    /// tone's level would dip.)
    #[test]
    #[expect(clippy::needless_range_loop, reason = "the index is the sample's time")]
    fn the_passing_sound_is_as_late_as_the_plugins_in_the_mix() {
        let latency = 100;
        let shift = 96;
        let fades = Fades::new(1, BLOCK, RATE);
        let mut p = Place::new(Box::new(Dry), false);
        let (mut at, mut out) = (0, Vec::new());
        p.put(
            Box::new(Late::new(1.0, latency)),
            false,
            fades.make(latency as u32),
        );
        play(&mut p, &mut at, 20, &mut out);
        for n in 0..=latency {
            assert_eq!(out[n], tone(n), "as it came while the delay fills ({n})");
        }
        for n in latency + shift..at {
            assert!((out[n] - tone(n - latency)).abs() < 1e-6, "late at {n}");
        }
        let left = at;
        p.bypass(true, fades.make(latency as u32));
        play(&mut p, &mut at, 20, &mut out);
        for n in left..left + latency + 960 {
            assert!((out[n] - tone(n - latency)).abs() < 1e-6, "late at {n}");
        }
        for n in left + latency + 960 + shift..at {
            assert_eq!(out[n], tone(n), "as it came at {n}");
        }
    }

    /// Turned round while a fade is under way, that one ends first; turned twice, it ends
    /// where it was going. No jump in either.
    #[test]
    fn turned_round_in_the_middle_it_does_not_jump() {
        let fades = Fades::new(1, BLOCK, RATE);
        let mut p = Place::new(Box::new(Late::new(0.0, 0)), false);
        let (mut at, mut out) = (0, Vec::new());
        play(&mut p, &mut at, 2, &mut out);
        p.bypass(true, fades.make(0));
        play(&mut p, &mut at, 3, &mut out);
        p.bypass(false, fades.make(0));
        play(&mut p, &mut at, 30, &mut out);
        assert!(p.runs() && p.fade.is_none());
        assert_eq!(*out.last().unwrap(), 0.0, "the plugin's (silent)");
        p.bypass(true, fades.make(0));
        play(&mut p, &mut at, 3, &mut out);
        p.bypass(false, fades.make(0));
        p.bypass(true, fades.make(0));
        p.bypass(true, fades.make(0));
        play(&mut p, &mut at, 30, &mut out);
        assert!(!p.runs(), "bypassed, as asked last");
        assert!(largest_step(&out) <= (step() + 0.5 / 960.0) * 1.01);
        // (Those before went as the last was made.)
        assert_eq!(fades.spent.try_iter().count(), 2, "every buffer comes back");
    }

    /// Its plugin taken out in the middle of a fade: the sound passes, and a bypass asked
    /// for meanwhile holds.
    #[test]
    fn a_plugin_taken_out_lets_the_sound_pass() {
        let fades = Fades::new(1, BLOCK, RATE);
        let mut p = Place::new(Box::new(Late::new(0.0, 0)), true);
        let (mut at, mut out) = (0, Vec::new());
        p.bypass(false, fades.make(0));
        play(&mut p, &mut at, 1, &mut out);
        p.bypass(true, fades.make(0));
        p.take();
        assert!(p.bypass && !p.runs());
        p.put(Box::new(Late::new(0.0, 0)), true, fades.make(0));
        assert!(!p.runs(), "put in bypassed");
        let from = at;
        play(&mut p, &mut at, 2, &mut out);
        assert!((from..at).all(|n| out[n] == tone(n)));
    }
}
