//! The program's inputs: all routed sound is played by the sound engine, each transmitter
//! at its own delay. The program's buffer switch takes the place of a sound card's call
//! (`idn_audio::timed_pull`).
//!
//! The inputs have no last stage of their own: they are channels apart, in floating point,
//! and what the program makes of them has its own.

use idn_audio::timed_pull::{self, PullSettings, PulledIn, PulledOut};
use idn_audio::timed_recv::DelayMode;
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::routing::{AudioReceiver, RoutedBlock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// How a transmitter's delay is chosen: the site's figure where it sets one, else the one
/// set by hand (0: the lowest there can be), else what the path needs.
pub(super) fn delay_mode(site_ms: Option<u32>, own_ms: Option<u32>) -> DelayMode {
    match site_ms.or(own_ms) {
        Some(0) => DelayMode::Lowest,
        Some(ms) => DelayMode::Set(ms),
        None => DelayMode::Auto,
    }
}

/// A delay of `us` microseconds in frames at `rate`, rounded up.
pub(super) fn delay_frames(us: u32, rate: u32) -> u32 {
    let frames = (u64::from(us) * u64::from(rate)).div_ceil(1_000_000);
    frames.min(i32::MAX as u64 / 2) as u32
}

/// Both sides of the inputs, shared by the router's threads and the driver's clock.
#[derive(Clone)]
pub(super) struct Routed {
    sound: PulledIn,
    /// The clock's side, while no clock has it.
    out: Arc<Mutex<Option<PulledOut>>>,
    /// Each transmitter's delay as last seen, µs, and the longest of them. (Never held on
    /// the clock's thread.)
    delays: Arc<Mutex<Vec<(String, u32)>>>,
    longest_us: Arc<AtomicU32>,
}

impl Routed {
    pub(super) fn new(rate: u32, channels: u16, longest_us: Arc<AtomicU32>) -> Routed {
        // (A driver joined anew: nothing plays yet.)
        longest_us.store(0, Ordering::Relaxed);
        let (sound, out) = timed_pull::ends(rate, channels, PullSettings::by_due_times());
        Routed {
            sound,
            out: Arc::new(Mutex::new(Some(out))),
            delays: Arc::default(),
            longest_us,
        }
    }

    pub(super) fn report_to(&self, rx: &AudioReceiver) {
        self.sound.report_to(rx);
    }

    /// A routed block.
    pub(super) fn arrived(&self, b: &RoutedBlock<'_>, mode: DelayMode) {
        self.sound.arrived(b, mode);
        let delay = self.sound.playout(b.tx);
        self.note(b.tx, delay.map(|p| (p.delay_ms * 1_000.0).ceil() as u32));
    }

    /// A transmitter was connected to again: its count of samples begins anew.
    pub(super) fn connected(&self, tx: &str) {
        self.sound.connected(tx);
    }

    pub(super) fn gone(&self, tx: &str) {
        self.sound.gone(tx);
        self.note(tx, None);
    }

    /// Transmitter `tx`'s delay now (`None`: it plays nothing here).
    fn note(&self, tx: &str, us: Option<u32>) {
        let mut delays = self.delays.lock_ok();
        match (delays.iter().position(|(of, _)| of == tx), us) {
            (Some(i), Some(us)) => delays[i].1 = us,
            (Some(i), None) => {
                delays.swap_remove(i);
            }
            (None, Some(us)) => delays.push((tx.to_owned(), us)),
            (None, None) => {}
        }
        let longest = delays.iter().map(|(_, us)| *us).max().unwrap_or(0);
        self.longest_us.store(longest, Ordering::Relaxed);
    }

    /// Another rate (no clock runs): the clock's side made anew.
    pub(super) fn set_rate(&self, rate: u32, channels: u16) {
        let out = self.sound.anew(rate, channels);
        let old = self.out.lock_ok().replace(out);
        drop(old);
        self.delays.lock_ok().clear();
        self.longest_us.store(0, Ordering::Relaxed);
    }

    /// The clock's side, for a clock that starts. (`None`: another still has it.)
    pub(super) fn take(&self) -> Option<PulledOut> {
        self.out.lock_ok().take()
    }

    /// Back from a clock that ends, unless one was made anew meanwhile.
    pub(super) fn give_back(&self, out: PulledOut) {
        let mut slot = self.out.lock_ok();
        if slot.is_none() {
            *slot = Some(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_audio::timed_recv::Arrival;
    use idn_sound::time::{Account, Clock, Ns, length_ns};

    const RATE: u32 = 48_000;
    const FRAMES: usize = 256;
    const MS: i64 = 1_000_000;
    const START_S: i64 = 1_000;
    const SITE: Clock = Clock::Site(0x51DE);

    #[test]
    fn the_site_s_delay_wins_over_the_driver_s_own() {
        assert_eq!(delay_mode(None, None), DelayMode::Auto);
        assert_eq!(delay_mode(None, Some(20)), DelayMode::Set(20));
        assert_eq!(delay_mode(Some(35), Some(20)), DelayMode::Set(35));
        assert_eq!(delay_mode(Some(35), None), DelayMode::Set(35));
        assert_eq!(delay_mode(None, Some(0)), DelayMode::Lowest);
    }

    /// The latency told to the program is that of the transmitter with the longest delay,
    /// and falls when that one goes.
    #[test]
    fn the_longest_delay_is_told() {
        let longest = Arc::new(AtomicU32::new(7));
        let r = Routed::new(RATE, 2, longest.clone());
        assert_eq!(longest.load(Ordering::Relaxed), 0);
        r.note("A (Mic)", Some(9_000));
        r.note("B (Mic)", Some(12_500));
        assert_eq!(longest.load(Ordering::Relaxed), 12_500);
        assert_eq!(delay_frames(12_500, RATE), 600);
        r.gone("B (Mic)");
        assert_eq!(longest.load(Ordering::Relaxed), 9_000);
        r.set_rate(96_000, 2);
        assert_eq!(longest.load(Ordering::Relaxed), 0);
    }

    /// A clock that ends after the rate was changed does not put the old side back.
    #[test]
    fn a_side_made_anew_stays() {
        let r = Routed::new(RATE, 2, Arc::default());
        let old = r.take().expect("no clock has it");
        assert!(r.take().is_none());
        r.give_back(old);
        let old = r.take().expect("given back");
        r.set_rate(44_100, 2);
        r.give_back(old);
        assert!(r.take().is_some() && r.take().is_none());
    }

    /// In pretend time: two transmitters, one's blocks 3 ms later on the way than the
    /// other's, click at the same moments. The program has both clicks in the same frame,
    /// at the delay set after they were taken, by the time its buffers were due, although
    /// the clock's thread wakes up to 2 ms late.
    #[test]
    fn clicks_reach_the_program_together_at_the_delay_set() {
        const BLOCK: i64 = 480;
        let r = Routed::new(RATE, 2, Arc::default());
        let mut out = r.take().expect("no clock has it");
        let start = Ns::from(START_S) * 1_000_000_000;
        let sources = [("A (Mic)", 0u16, MS), ("B (Mic)", 1, 4 * MS)];
        let mut sent = [0i64; 2];
        let mut heard = [Vec::new(), Vec::new()];
        for k in 0..950i64 {
            let due = length_ns(k * FRAMES as i64, RATE);
            for (&(source, to, way), sent) in sources.iter().zip(&mut sent) {
                while (*sent + 1) * 10 * MS + way <= due {
                    let first = START_S * i64::from(RATE) + *sent * BLOCK;
                    *sent += 1;
                    let row: Vec<f32> = (0..BLOCK)
                        .map(|i| f32::from((first + i) % i64::from(RATE) == 0) * 0.8)
                        .collect();
                    let arrival = Arrival {
                        source,
                        account: &Account::taken(first, RATE, SITE),
                        trip: None,
                        channels: std::slice::from_ref(&row),
                        numbers: None,
                        map: &[(0, to)],
                        mode: delay_mode(Some(40), Some(10)),
                    };
                    let at = start + Ns::from(*sent * 10 * MS + way);
                    r.sound.arrived_at(&arrival, at, SITE);
                }
            }
            let late = [0, 2 * MS, MS, 2 * MS][(k % 4) as usize];
            let mut mix = vec![0f32; FRAMES * 2];
            out.add_at(&mut mix, late, 0, start + Ns::from(due + late), SITE);
            for (i, _) in mix.iter().enumerate().filter(|(_, x)| **x > 0.4) {
                heard[i % 2].push(k * FRAMES as i64 + (i / 2) as i64);
            }
        }
        for second in 2..5 {
            let want = second * i64::from(RATE) + 40 * 48;
            for heard in &heard {
                let near = heard.iter().map(|at| (at - want).abs()).min();
                assert!(near.is_some_and(|off| off <= 2), "{near:?} frames off");
            }
        }
        let delay = r.sound.playout("A (Mic)").expect("it plays").delay_ms;
        assert!((delay - 40.0).abs() < 0.1, "{delay}");
    }
}
