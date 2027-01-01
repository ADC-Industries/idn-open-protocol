//! A routed receiver whose blocks somebody else asks for: an ASIO program's buffer switch,
//! a network's packet clock, a plugin's process call. What is routed to it is played on
//! the sound engine ([`crate::timed_recv`]), each transmitter by its numbers at a delay of
//! its own, and the caller's blocks take the place of a sound card's.
//!
//! [`PulledIn`] is the receiving threads' side and the Node's, [`PulledOut`] the caller's:
//! on its thread it takes no memory, waits for nothing and writes no line.
//!
//! # When a block is heard
//!
//! A caller that knows when a block was **due** (it cuts them by a clock of its own) says
//! so, and how long after that moment the block is heard ([`PulledOut::add_due`]): the
//! sound is placed by the moment it was due, however late the thread woke for it. One that
//! does not know says nothing ([`PulledOut::add_now`]): the moments are then found from its
//! earliest calls, as a sound card's are.
//!
//! # When the caller stands still
//!
//! A caller that asked for nothing for a while (a program stopped and started again), or
//! that left blocks out, has a count of frames that says nothing any more. Its clock is
//! then found anew and each source goes on at its delay.

use crate::places::Places;
use crate::timed;
use crate::timed_recv::{
    self, Arrival, DelayMode, ReceiveSettings, Receiver, ReceiverOut, RoutePlayout,
};
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::routing::{AudioReceiver, RoutedBlock};
use idn_sound::time::{Clock, Ns, length_ns};
use std::sync::{Arc, Mutex};

/// How a receiver plays whose blocks somebody else asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullSettings {
    pub receive: ReceiveSettings,
    /// A caller that asks for nothing for this long after what it took had been played
    /// stood still, in nanoseconds.
    pub stall_ns: i64,
    /// The most a caller is held to have taken ahead (some ask for many blocks at once and
    /// then for none), in nanoseconds.
    pub ahead_ns: i64,
}

impl Default for PullSettings {
    fn default() -> Self {
        Self {
            receive: ReceiveSettings::default(),
            stall_ns: 100_000_000,
            ahead_ns: 500_000_000,
        }
    }
}

impl PullSettings {
    /// For a caller that says when its blocks were due: none is late by that, and the
    /// margin for uneven calls is not needed.
    pub fn by_due_times() -> Self {
        Self {
            receive: ReceiveSettings {
                margin_ns: 0,
                ..ReceiveSettings::default()
            },
            ..Self::default()
        }
    }
}

/// The receiving side: what arrives goes in here, from each transmitter's thread, and its
/// state is read here. Another handle on the same when cloned.
#[derive(Clone)]
pub struct PulledIn {
    /// (Held only to take the receiver out.)
    receiver: Arc<Mutex<Receiver>>,
    /// Counts the samples of transmitters that give their sound no place. (Held for that
    /// alone.)
    places: Arc<Mutex<Places>>,
    settings: PullSettings,
}

/// Both sides, for blocks of `rate` frames a second and `channels` channels. Not on a sound
/// thread.
pub fn ends(rate: u32, channels: u16, settings: PullSettings) -> (PulledIn, PulledOut) {
    let (receiver, out) = timed_recv::ends(rate, channels, settings.receive);
    let sound = PulledIn {
        receiver: Arc::new(Mutex::new(receiver)),
        places: Arc::default(),
        settings,
    };
    (sound, PulledOut::new(out, rate, channels, settings))
}

impl PulledIn {
    fn receiver(&self) -> Receiver {
        self.receiver.lock_ok().clone()
    }

    /// The caller's side made anew, at another rate: what arrives from here on is played
    /// there, and the side before it has nothing more to play. Not on a sound thread.
    pub fn anew(&self, rate: u32, channels: u16) -> PulledOut {
        let (receiver, out) = timed_recv::ends(rate, channels, self.settings.receive);
        let old = std::mem::replace(&mut *self.receiver.lock_ok(), receiver);
        drop(old);
        PulledOut::new(out, rate, channels, self.settings)
    }

    /// Each route's playout to the Node with `rx`'s state, what the receiver needs to the
    /// site, and the site's floor for it back (§A.14).
    pub fn report_to(&self, rx: &AudioReceiver) {
        let of = self.clone();
        rx.playouts_from(move |tx| of.playout(tx));
        let of = self.clone();
        rx.need_from(move |floor| {
            let receiver = of.receiver();
            receiver.follow_floor(floor);
            receiver.need_ms().map(|ms| ms.ceil() as u32)
        });
    }

    /// A routed block, its transmitter's delay chosen by `mode`. One that comes without its
    /// place on the timeline has its samples counted here ([`Places`]), and is played by
    /// that from when it arrives.
    pub fn arrived(&self, b: &RoutedBlock<'_>, mode: DelayMode) {
        let (now, clock) = timed::now();
        self.block_at(b, mode, now, clock);
    }

    /// Block `b` that arrived at `now`, read from `clock`.
    fn block_at(&self, b: &RoutedBlock<'_>, mode: DelayMode, now: Ns, clock: Clock) {
        let account = self.places.lock_ok().of(b.tx, b.audio, now);
        let arrival = Arrival {
            source: b.tx,
            account: &account,
            trip: b.audio.trip,
            channels: &b.audio.channels,
            numbers: b.numbers,
            map: b.map,
            mode,
        };
        self.receiver().arrived_at(&arrival, now, clock);
    }

    /// A block that arrived at `now`, read from `clock`.
    pub fn arrived_at(&self, arrival: &Arrival<'_>, now: Ns, clock: Clock) {
        self.receiver().arrived_at(arrival, now, clock);
    }

    /// A transmitter was connected to again: it may be another program by now.
    pub fn connected(&self, tx: &str) {
        self.places.lock_ok().connected(tx);
    }

    /// A transmitter no longer routed: its sound fades out.
    pub fn gone(&self, tx: &str) {
        self.places.lock_ok().gone(tx);
        self.receiver().gone(tx);
    }

    /// How a transmitter is played. `None` until it has played.
    pub fn playout(&self, tx: &str) -> Option<RoutePlayout> {
        self.receiver().playout(tx)
    }
}

/// The caller's side. Lives where the blocks are asked for.
pub struct PulledOut {
    out: ReceiverOut,
    rate: u32,
    channels: usize,
    settings: PullSettings,
    /// When what was taken so far has been played, and the clock that was read from.
    taken: Option<(Ns, Clock)>,
}

impl PulledOut {
    fn new(out: ReceiverOut, rate: u32, channels: u16, settings: PullSettings) -> Self {
        Self {
            out,
            rate,
            channels: usize::from(channels.max(1)),
            settings,
            taken: None,
        }
    }

    /// Adds the transmitters' sound to `mix`, the caller's next block, its channels side by
    /// side. It was due at `due_mono` (this machine's steady clock,
    /// `idn_open_protocol::ptp::mono_ns`), and its first frame is heard `output_ns` after
    /// that. To be called for every block, also while nothing plays.
    pub fn add_due(&mut self, mix: &mut [f32], due_mono: i64, output_ns: i64) {
        // (In this order: put aside between the two, the block only looks late.)
        let late_ns = idn_open_protocol::ptp::mono_ns().saturating_sub(due_mono);
        let (now, clock) = timed::now();
        self.add_at(mix, late_ns, output_ns, now, clock);
    }

    /// The same for a caller that does not know when its block was due: it is taken now.
    pub fn add_now(&mut self, mix: &mut [f32]) {
        let (now, clock) = timed::now();
        self.add_at(mix, 0, 0, now, clock);
    }

    /// The same for a call at the time `now`, read from `clock`, `late_ns` after the block
    /// was due.
    pub fn add_at(&mut self, mix: &mut [f32], late_ns: i64, output_ns: i64, now: Ns, clock: Clock) {
        // The call counts as made when the block was due. (One made before that is made
        // when it is made, and heard that much later.)
        let late = late_ns.max(0);
        let at = now - Ns::from(late);
        let latency = output_ns.max(0).saturating_add(late - late_ns);
        let mut played = at;
        if let Some((until, on)) = self.taken
            && on == clock
        {
            if at - until > Ns::from(self.settings.stall_ns) {
                self.begin_anew();
            } else {
                played = until.clamp(at, at + Ns::from(self.settings.ahead_ns.max(0)));
            }
        }
        let frames = mix.len() / self.channels;
        let length = Ns::from(length_ns(frames as i64, self.rate));
        self.taken = Some((played + length, clock));
        self.out.add_at(mix, self.channels, latency, at, clock);
    }

    /// The caller left blocks out: said as a fault of the output, and its clock is found
    /// anew.
    pub fn skipped(&mut self) {
        self.out.card_fault(1);
        self.begin_anew();
    }

    /// The caller's blocks begin anew: its clock is found again from the next one on, and
    /// each source goes on at its delay.
    pub fn begin_anew(&mut self) {
        if self.taken.take().is_some() {
            self.out.begin_anew();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::input::AudioIn;
    use idn_open_protocol::media::AudioHeader;
    use idn_sound::time::Account;
    use std::time::Instant;

    const RATE: u32 = 48_000;
    const BLOCK: i64 = 240;
    const MS: i64 = 1_000_000;
    const START_S: i64 = 1_000;
    const SITE: Clock = Clock::Site(0x51DE);

    fn start() -> Ns {
        Ns::from(START_S) * 1_000_000_000
    }

    /// A transmitter that clicks at each whole second, its blocks of 5 ms arriving as they
    /// end, and a caller of 5 ms blocks.
    struct Rig {
        sound: PulledIn,
        out: PulledOut,
        /// Its blocks say their place on the timeline.
        numbered: bool,
        sent: i64,
        /// When clicks were heard, in nanoseconds from the start.
        heard: Vec<i64>,
        /// The frames taken, and at which of them clicks were.
        frames: i64,
        at_frame: Vec<i64>,
    }

    impl Rig {
        fn new(settings: PullSettings) -> Self {
            let (sound, out) = ends(RATE, 1, settings);
            Self {
                sound,
                out,
                numbered: true,
                sent: 0,
                heard: Vec::new(),
                frames: 0,
                at_frame: Vec::new(),
            }
        }

        /// The caller's block due `due_ns` after the start, asked for `late_ns` later and
        /// heard `output_ns` after it was due; `told`: it says how late it is.
        fn step(&mut self, due_ns: i64, late_ns: i64, output_ns: i64, told: bool) {
            while (self.sent + 1) * 5 * MS <= due_ns {
                let first = START_S * i64::from(RATE) + self.sent * BLOCK;
                self.sent += 1;
                let row: Vec<f32> = (0..BLOCK)
                    .map(|i| f32::from((first + i) % i64::from(RATE) == 0) * 0.8)
                    .collect();
                let at = start() + Ns::from(self.sent * 5 * MS);
                // (Stamped, in 100 ns, by a clock far from this machine's.)
                let stamp = 17_000_000_000_000_000 + self.sent * 50_000;
                let header = AudioHeader {
                    fourcc: AudioHeader::FOWT,
                    samples: row.len() as u32,
                    channels: 1,
                    sample_rate: RATE,
                    timecode: stamp,
                    timestamp: stamp,
                    metadata: None,
                    account: None,
                };
                let mut audio = AudioIn::new(header, vec![row], "test", Instant::now());
                audio.account = (self.numbered).then(|| Account::taken(first, RATE, SITE));
                let mode = DelayMode::Set(40);
                let block = RoutedBlock {
                    tx: "A (Mic)",
                    audio: &audio,
                    map: &[(0, 0)],
                    numbers: None,
                    latency_ms: None,
                };
                self.sound.block_at(&block, mode, at, SITE);
            }
            let mut mix = vec![0.0; BLOCK as usize];
            let now = start() + Ns::from(due_ns + late_ns);
            let said = if told { late_ns } else { 0 };
            self.out.add_at(&mut mix, said, output_ns, now, SITE);
            for (i, x) in mix.iter().enumerate() {
                if *x > 0.4 {
                    let frame = length_ns(i as i64, RATE);
                    self.heard.push(due_ns + output_ns + frame);
                    self.at_frame.push(self.frames + i as i64);
                }
            }
            self.frames += BLOCK;
        }

        /// How far the nearest click heard is from 40 ms after second `second`.
        fn off(&self, second: i64) -> Option<i64> {
            let want = second * 1_000 * MS + 40 * MS;
            self.heard.iter().map(|at| (at - want).abs()).min()
        }
    }

    const LATE: [i64; 4] = [0, 2 * MS, MS, 2 * MS];

    /// A click is heard at the delay set, the time to the listener's ear counted in,
    /// although the caller comes up to 2 ms late: exactly when it says so, and within
    /// a millisecond when it does not know.
    #[test]
    fn a_click_is_heard_at_the_delay_set() {
        for (told, most) in [(true, MS / 20), (false, MS)] {
            let mut rig = Rig::new(PullSettings::by_due_times());
            for n in 0..1_000 {
                rig.step(n * 5 * MS, LATE[(n % 4) as usize], 3 * MS, told);
            }
            for second in 2..4 {
                let off = rig.off(second);
                assert!(off.is_some_and(|off| off <= most), "{told}: {off:?}");
            }
        }
    }

    /// A transmitter whose blocks say no place on the timeline is played all the same, at
    /// the delay set from when they arrive, and is on the state like any other until it goes.
    #[test]
    fn a_source_without_numbers_is_counted_and_played() {
        let mut rig = Rig::new(PullSettings::by_due_times());
        rig.numbered = false;
        for n in 0..1_000 {
            rig.step(n * 5 * MS, LATE[(n % 4) as usize], 3 * MS, true);
        }
        for second in 2..4 {
            let off = rig.off(second);
            assert!(off.is_some_and(|off| off <= MS), "{off:?}");
        }
        let p = rig.sound.playout("A (Mic)").expect("it plays");
        assert!((p.delay_ms - 40.0).abs() < 0.1, "{p:?}");
        rig.sound.gone("A (Mic)");
        assert!(rig.sound.playout("A (Mic)").is_none());
    }

    /// A caller that stood still for a second and a half, and one that says it left 50 ms
    /// out, have the sound at its delay again at once, not as much later as they were away.
    #[test]
    fn after_a_pause_the_sound_is_at_its_delay_at_once() {
        for (away, says) in [(1_500 * MS, false), (50 * MS, true)] {
            let mut rig = Rig::new(PullSettings::by_due_times());
            // The next click is heard 100 ms after the pause.
            let back = 4_940 * MS;
            let mut due = 0;
            while due < 6_000 * MS {
                rig.step(due, 0, 0, true);
                due += 5 * MS;
                if due == back - away {
                    due = back;
                    if says {
                        rig.out.skipped();
                    }
                }
            }
            let off = rig.off(5);
            assert!(off.is_some_and(|off| off <= MS), "{away}: {off:?}");
        }
    }

    /// A caller that takes 100 ms at once and then nothing for as long does not count as
    /// one that stood still: each click comes at the same place in what it takes, the
    /// delay after the burst's last block.
    #[test]
    fn blocks_taken_in_bursts_are_no_pause() {
        let settings = PullSettings {
            stall_ns: 50 * MS,
            ..PullSettings::by_due_times()
        };
        let mut rig = Rig::new(settings);
        for n in 0..1_000 {
            rig.step(n / 20 * 100 * MS, 0, 0, true);
        }
        for second in 2..4 {
            // (95 ms: the 19 blocks taken before the last one at the same moment.)
            let want = second * i64::from(RATE) + (40 + 95) * i64::from(RATE) / 1_000;
            let off = rig.at_frame.iter().map(|at| (at - want).abs()).min();
            assert!(off.is_some_and(|off| off <= 48), "{second}: {off:?}");
        }
    }

    /// Made anew at another rate, what arrives plays at that rate, at the same delay.
    #[test]
    fn made_anew_the_new_side_plays() {
        let mut rig = Rig::new(PullSettings::by_due_times());
        for n in 0..200 {
            rig.step(n * 5 * MS, 0, 0, true);
        }
        rig.out = rig.sound.anew(RATE, 1);
        for n in 200..700 {
            rig.step(n * 5 * MS, 0, 0, true);
        }
        let off = rig.off(3);
        assert!(off.is_some_and(|off| off <= MS), "{off:?}");
        assert!(rig.sound.playout("A (Mic)").is_some());
    }
}
