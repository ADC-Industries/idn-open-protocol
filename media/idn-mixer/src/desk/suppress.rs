//! Noise suppression in the desk: a channel's, right after its input delay, and a bus's,
//! before its fader. Either kind ([`DenoiseKind`]) runs beside the sound as it came, which
//! is delayed as much, and comes in and goes out by a crossfade between the two: no gap and
//! no click when it is switched on or off, changed to the other kind or changed in amount.
//! One that isn't on does no work once its fade is over.

use super::*;
use idn_dsp::denoise::RateDenoiser;
use idn_dsp::low_delay::{Learned, LowDelay};

/// The delay a kind of noise suppression adds at `hz`, in samples.
pub fn denoise_latency(kind: DenoiseKind, hz: u32) -> usize {
    match kind {
        DenoiseKind::Speech => idn_dsp::denoise::latency(hz),
        DenoiseKind::LowDelay => idn_dsp::low_delay::latency(hz),
    }
}

/// How late `s` has the channels for noise suppression, in samples: as much as the slowest
/// kind any channel in use (`active`) has on, all alike, so they stay in line.
pub fn channels_denoise_latency(s: &Settings, hz: u32, active: impl Fn(usize) -> bool) -> usize {
    (0..s.channels.len())
        .filter(|&i| active(i))
        .map(|i| Want::channel(&s.channels[s.lead_of(i)]).latency(hz))
        .max()
        .unwrap_or(0)
}

/// How late bus strip `k`'s own noise suppression has it in `s`, in samples.
pub fn bus_denoise_latency(s: &Settings, k: usize, hz: u32) -> usize {
    s.bus(k).map_or(0, |b| Want::bus(b).latency(hz))
}

/// What a strip's settings ask of its noise suppression.
#[derive(Debug, Clone, Copy)]
pub(super) struct Want {
    on: bool,
    kind: DenoiseKind,
    /// 0–100.
    amount: f32,
}

impl Want {
    pub(super) fn channel(c: &Channel) -> Want {
        Want {
            on: c.denoise,
            kind: c.denoise_kind,
            amount: c.denoise_amount,
        }
    }

    pub(super) fn bus(b: &Bus) -> Want {
        Want {
            on: b.denoise,
            kind: b.denoise_kind,
            amount: b.denoise_amount,
        }
    }

    /// Whether the low-delay kind is on.
    fn low_delay(self) -> bool {
        self.on && self.kind == DenoiseKind::LowDelay
    }

    /// The delay asked for, in samples.
    fn latency(self, hz: u32) -> usize {
        if self.on {
            denoise_latency(self.kind, hz)
        } else {
            0
        }
    }

    /// The suppressed sound's share: the network's is the amount (the rest is the sound as
    /// it came); the low-delay kind takes its amount itself, as how far it turns down.
    fn share(self) -> f32 {
        match self.kind {
            DenoiseKind::Speech => (self.amount / 100.0).clamp(0.0, 1.0),
            DenoiseKind::LowDelay => 1.0,
        }
    }
}

/// A suppressor of either kind.
#[derive(Clone)]
enum Unit {
    Speech(Box<RateDenoiser>),
    LowDelay(Box<LowDelay>),
}

impl Unit {
    /// A new one, the frames of several begun at places spread over a frame's time: those
    /// of a pair's two sides (the same `place`) at the same one. (All began together, and
    /// one block did the work of all of them.)
    fn new(kind: DenoiseKind, hz: u32, place: usize) -> Unit {
        // (Each place far from the ones before it, however many there are.)
        let place = place * 297 % idn_dsp::denoise::FRAME;
        match kind {
            DenoiseKind::Speech => Unit::Speech(Box::new(RateDenoiser::placed(hz, place))),
            DenoiseKind::LowDelay => Unit::LowDelay(Box::new(LowDelay::placed(hz, place))),
        }
    }

    fn run(&mut self, x: &mut [f32]) {
        match self {
            Unit::Speech(d) => d.run(x),
            Unit::LowDelay(d) => d.run(x),
        }
    }
}

/// Whose suppressor: a channel's (from 0), or one side of a bus strip's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whose {
    Channel(usize),
    Bus(usize, usize),
}

impl Whose {
    /// Its [`Unit::new`]'s place.
    fn place(self) -> usize {
        match self {
            Whose::Channel(i) => i / 2,
            Whose::Bus(k, _) => k,
        }
    }
}

/// A strip whose room is learned: a channel (from 0; a linked pair as one), or a bus strip
/// ([`named_bus`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearnStrip {
    Channel(usize),
    Bus(usize),
}

/// What learning is refused with on a strip that has no use for it, and too soon.
const NO_LOW_DELAY: &str = "noise learning: the strip's noise suppression isn't on with \
                            denoise_kind \"low_delay\" (the speech kind has no use for it)";
const TOO_SHORT: &str = "noise learning: less than half a second of sound heard yet (it goes on)";

/// Room for what a stop of learning gives ([`Desk::learn_stop_into`]): what each side of the
/// strip heard. Made, and its print, off the desk's thread.
pub struct LearnRoom([Learned; 2]);

impl LearnRoom {
    /// Empty, for a desk at `hz`.
    pub fn new(hz: u32) -> LearnRoom {
        LearnRoom([Learned::with_room(hz), Learned::with_room(hz)])
    }

    /// The room as learned: of two sides, the mean. (None when nothing was.)
    pub fn print(&self) -> NoisePrint {
        let learned = self.0.iter().filter_map(Learned::print);
        NoisePrint(learned.reduce(|a, b| a.with(&b)))
    }
}

/// A suppressor a settings change turns on that isn't made yet ([`Desk::needed_into`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DenoiserNeed {
    whose: Whose,
    kind: DenoiseKind,
}

/// One made off the desk's thread ([`Prepared::make`]), with its delay lines; afterwards
/// what it replaced, or all of it where there was one already.
pub(super) struct MadeDenoiser {
    need: DenoiserNeed,
    unit: Option<Unit>,
    rest: Delay,
    dry: Option<Delay>,
}

impl MadeDenoiser {
    pub(super) fn new(need: DenoiserNeed, hz: u32) -> MadeDenoiser {
        MadeDenoiser {
            need,
            unit: Some(Unit::new(need.kind, hz, need.whose.place())),
            rest: Delay::with_room(hz, 0),
            // (A channel has its own from the start.)
            dry: matches!(need.whose, Whose::Bus(..)).then(|| Delay::with_room(hz, 0)),
        }
    }
}

/// One kind's place in a strip.
#[derive(Clone)]
struct Slot {
    /// Made when it is first turned on, off the clock thread, and kept.
    unit: Option<Unit>,
    running: bool,
    /// Samples until its sound may come in: what it still holds from before, and its first,
    /// unsettled frames.
    wait: usize,
    /// Its share of what is heard now.
    share: f32,
    /// What its sound waits besides its own delay, to be as late as the strip's.
    rest: Delay,
}

/// The kinds' slots, in this order: the second is laid over the first.
const SPEECH: usize = 0;
const LOW_DELAY: usize = 1;

fn slot_of(kind: DenoiseKind) -> usize {
    match kind {
        DenoiseKind::Speech => SPEECH,
        DenoiseKind::LowDelay => LOW_DELAY,
    }
}

/// One mono signal's noise suppression.
#[derive(Clone)]
pub(super) struct Suppress {
    hz: u32,
    slots: [Slot; 2],
    /// The sound as it came, as late as the suppressed.
    dry: Delay,
    /// Not run yet: what is on from the first block is in from it, with nothing to fade
    /// from.
    fresh: bool,
    /// A bus's: how late it is now, and the samples its dry line has heard (0: at rest).
    late: usize,
    heard: usize,
    /// The room its low-delay kind goes by.
    print: NoisePrint,
}

/// 10 ms at `hz`: a frame of the network's, and a crossfade.
fn ten_ms(hz: u32) -> usize {
    (hz / 100) as usize
}

impl Suppress {
    /// None on, nothing allocated.
    pub(super) fn new(hz: u32) -> Suppress {
        let slot = || Slot {
            unit: None,
            running: false,
            wait: 0,
            share: 0.0,
            rest: Delay::new(hz),
        };
        Suppress {
            hz,
            slots: [slot(), slot()],
            dry: Delay::new(hz),
            fresh: true,
            late: 0,
            heard: 0,
            print: NoisePrint::default(),
        }
    }

    /// [`Suppress::new`] with its dry line's room made: a channel's, which runs always (the
    /// channel is as late as the others whether its own is on or not).
    pub(super) fn with_line(hz: u32) -> Suppress {
        Suppress {
            dry: Delay::with_room(hz, 0),
            ..Suppress::new(hz)
        }
    }

    /// Whether what `want` asks for is still to be made.
    fn lacks(&self, want: Want) -> bool {
        want.on && self.slots[slot_of(want.kind)].unit.is_none()
    }

    /// Takes in one made ahead, where there is none: nothing made or freed here.
    fn take(&mut self, made: &mut MadeDenoiser) {
        let slot = &mut self.slots[slot_of(made.need.kind)];
        if slot.unit.is_none() {
            slot.unit = made.unit.take();
            std::mem::swap(&mut slot.rest, &mut made.rest);
            if let Some(Unit::LowDelay(d)) = &mut slot.unit {
                d.set_print(self.print.0.clone());
            }
        }
        if self.dry.buf.is_empty()
            && let Some(dry) = &mut made.dry
        {
            std::mem::swap(&mut self.dry, dry);
        }
    }

    /// Its low-delay suppressor, if there is one.
    fn low_delay(&mut self) -> Option<&mut LowDelay> {
        match &mut self.slots[LOW_DELAY].unit {
            Some(Unit::LowDelay(d)) => Some(d),
            _ => None,
        }
    }

    /// The settings' `print` given to its low-delay kind (nothing done while it is the
    /// same); learning given up once that kind isn't asked for.
    ///
    /// A print is always held as the settings in force hold it: the ones before, handed back
    /// with the change, are then the last to hold theirs, and it isn't freed here.
    fn settle(&mut self, want: Want, print: &NoisePrint) {
        if self.print != *print {
            self.print = print.clone();
            if let Some(d) = self.low_delay() {
                d.set_print(print.0.clone());
            }
        } else {
            self.print = print.clone();
            if let Some(d) = self.low_delay() {
                d.hold_print(print.0.as_ref());
            }
        }
        if !want.low_delay()
            && let Some(d) = self.low_delay()
        {
            d.learn_cancel();
        }
    }

    /// Whether it learns the room now.
    fn learning(&self) -> bool {
        matches!(&self.slots[LOW_DELAY].unit, Some(Unit::LowDelay(d)) if d.learning())
    }

    /// The delay of the kinds running, in samples (they may still be fading out).
    fn running_latency(&self) -> usize {
        [DenoiseKind::Speech, DenoiseKind::LowDelay]
            .into_iter()
            .filter(|&k| self.slots[slot_of(k)].running)
            .map(|k| denoise_latency(k, self.hz))
            .max()
            .unwrap_or(0)
    }

    /// The delay it needs now for `want`, in samples: what is asked for, and what still
    /// fades out.
    pub(super) fn needs(&self, want: Want) -> usize {
        want.latency(self.hz).max(self.running_latency())
    }

    /// How late a bus is by it now, in samples.
    fn late_now(&self, want: Want) -> usize {
        if self.fresh {
            want.latency(self.hz)
        } else {
            self.late
        }
    }

    /// Stopped and silent (its strip parked, or waking afresh from rest): what is on comes
    /// in again after what it holds from before is out, the sound as it came until then
    /// (its delay line starting silent). Nothing made or freed.
    pub(super) fn park(&mut self) {
        for s in &mut self.slots {
            (s.running, s.wait, s.share) = (false, 0, 0.0);
        }
        self.dry.restart();
        self.fresh = false;
    }

    /// As [`Suppress::park`], for a channel at rest whose suppression was turned off
    /// meanwhile (it would fade out only once the channel wakes, the others as late as it
    /// until then).
    pub(super) fn rest(&mut self, want: Want) {
        if !want.on && self.slots.iter().any(|s| s.running) {
            self.park();
        }
    }

    /// A channel's block, `x` in place, coming out `late` samples later: as late as every
    /// other channel, and at least what this one [`needs`](Suppress::needs). `room`: two
    /// buffers of a block.
    #[inline]
    pub(super) fn run(&mut self, x: &mut [f32], want: Want, late: usize, room: &mut Room) {
        self.run_at(x, want, late, late, room);
    }

    /// One side of a bus, as late as its own suppression makes it and no more; nothing done
    /// while it has none.
    pub(super) fn run_alone(&mut self, x: &mut [f32], want: Want, room: &mut Room) {
        let needs = self.needs(want);
        if needs == 0 && self.late == 0 && self.heard == 0 {
            self.fresh = false;
            return;
        }
        // It gets later once its line has heard as much (faded to at once, the line would
        // give silence for as long as it is late).
        if self.fresh || self.heard >= needs {
            self.late = needs;
        }
        self.run_at(x, want, self.late, needs, room);
        self.heard = (self.heard + x.len()).min(self.hz as usize);
        if needs == 0 && self.dry.len == 0 && self.dry.fade == 0 {
            // Off, faded out and in time again: at rest.
            self.dry.restart();
            self.heard = 0;
        }
    }

    /// A block, `late` samples late now and `soon` in a moment.
    #[inline]
    fn run_at(&mut self, x: &mut [f32], want: Want, late: usize, soon: usize, room: &mut Room) {
        if want.on {
            self.start(want, soon);
        }
        self.fresh = false;
        if !self.slots.iter().any(|s| s.running) {
            self.dry.run(x, late);
            return;
        }
        let [came, wet] = room;
        let (came, wet) = (&mut came[..x.len()], &mut wet[..x.len()]);
        came.copy_from_slice(x);
        self.dry.run(x, late);
        let wanted = want.on.then(|| slot_of(want.kind));
        // Whether the kind asked for is all in.
        let share = want.share();
        let is_in = |s: &[Slot; 2]| {
            wanted.is_some_and(|k| s[k].running && s[k].wait == 0 && s[k].share == share)
        };
        let settled = is_in(&self.slots);
        let step = 1.0 / ten_ms(self.hz) as f32;
        for (k, kind) in [DenoiseKind::Speech, DenoiseKind::LowDelay]
            .into_iter()
            .enumerate()
        {
            let slot = &mut self.slots[k];
            let Some(unit) = slot.unit.as_mut().filter(|_| slot.running) else {
                continue;
            };
            wet.copy_from_slice(came);
            if let Unit::LowDelay(d) = unit {
                d.set_amount(want.amount);
            }
            unit.run(wet);
            slot.rest
                .run(wet, late.saturating_sub(denoise_latency(kind, self.hz)));
            let to = match wanted {
                None => 0.0,
                Some(w) if w == k && slot.wait == 0 => share,
                // Not in yet.
                Some(w) if w == k => slot.share,
                // The other kind asked for: this one stays until that is in, and goes
                // where it lies over it (under it, it is dropped below, not heard).
                Some(_) if k == LOW_DELAY && settled => 0.0,
                Some(_) => slot.share,
            };
            blend(x, wet, &mut slot.share, to, step);
            slot.wait = slot.wait.saturating_sub(wet.len());
        }
        let covered = is_in(&self.slots);
        for (k, s) in self.slots.iter_mut().enumerate() {
            let over = s.share == 0.0 || (k == SPEECH && covered);
            if s.running && wanted != Some(k) && over {
                (s.running, s.wait, s.share) = (false, 0, 0.0);
            }
        }
    }

    /// The kind asked for started, if it isn't running.
    fn start(&mut self, want: Want, late: usize) {
        let (hz, fresh) = (self.hz, self.fresh);
        let slot = &mut self.slots[slot_of(want.kind)];
        if slot.running {
            return;
        }
        slot.running = true;
        slot.rest.restart();
        (slot.wait, slot.share) = if fresh {
            (0, want.share())
        } else {
            // (At least the slowest kind's delay: that turned on beside it makes this one
            // wait, and what it then plays must be there.)
            let most = late.max(denoise_latency(DenoiseKind::Speech, hz));
            (most + ten_ms(hz), 0.0)
        };
        // (Made with the settings that turned it on; here only if it wasn't.)
        let new = slot.unit.is_none();
        let unit = slot.unit.get_or_insert_with(|| Unit::new(want.kind, hz, 0));
        if let Unit::LowDelay(d) = unit {
            if new {
                d.set_print(self.print.0.clone());
            }
            d.set_amount(want.amount);
            d.reset();
        }
    }
}

/// Two buffers of a block, for the sound on its way to a suppressor and from it.
pub(super) type Room = [Vec<f32>; 2];

/// `over` laid over `x`, its share going from `share` to `to` by at most `step` a sample.
fn blend(x: &mut [f32], over: &[f32], share: &mut f32, to: f32, step: f32) {
    if *share == to {
        if to >= 1.0 {
            x.copy_from_slice(over);
        } else if to > 0.0 {
            for (v, &o) in x.iter_mut().zip(over) {
                *v += (o - *v) * to;
            }
        }
        return;
    }
    let mut now = *share;
    for (v, &o) in x.iter_mut().zip(over) {
        now = if (to - now).abs() <= step {
            to
        } else {
            now + step.copysign(to - now)
        };
        *v += (o - *v) * now;
    }
    *share = now;
}

/// A bus's noise suppression on its two channels: after its EQ, dynamics and plugins,
/// before its fader (so a fade isn't taken for the noise changing).
#[inline]
pub(super) fn bus_suppress(
    bus: &Bus,
    st: &mut BusState,
    l: usize,
    buses: &mut [Vec<f32>],
    room: &mut Room,
) {
    let want = Want::bus(bus);
    for (side, x) in st.nr.iter_mut().zip(&mut buses[l..l + 2]) {
        side.run_alone(x, want, room);
    }
}

impl Desk {
    /// The suppressors `s` turns on that aren't made yet, into a list made before (room for
    /// one a strip's side takes no memory here).
    pub(super) fn denoisers_needed_into(&self, s: &Settings, needs: &mut Vec<DenoiserNeed>) {
        let need = |whose, nr: &Suppress, want: Want| {
            nr.lacks(want).then_some(DenoiserNeed {
                whose,
                kind: want.kind,
            })
        };
        let channels = self
            .chans
            .strips
            .iter()
            .enumerate()
            .take(s.channels.len())
            .filter_map(|(i, st)| {
                let want = Want::channel(&s.channels[s.lead_of(i)]);
                need(Whose::Channel(i), &st.nr, want)
            });
        let buses = (0..BUS_STRIPS)
            .filter_map(|k| Some((k, self.bus_state(k)?, Want::bus(s.bus(k)?))))
            .flat_map(|(k, st, want)| {
                let sides = st.nr.iter().enumerate();
                sides.filter_map(move |(side, nr)| need(Whose::Bus(k, side), nr, want))
            });
        needs.clear();
        needs.extend(channels.chain(buses));
    }

    /// The suppressors `s` turns on put in their places: those made ahead (`made` keeps what
    /// wasn't taken, to be freed elsewhere), and any still missing made here (none, where
    /// the caller asked what is needed).
    pub(super) fn take_denoisers(&mut self, s: &Settings, made: &mut [MadeDenoiser]) {
        for m in made {
            self.take_denoiser(m);
        }
        let mut missing = Vec::new();
        self.denoisers_needed_into(s, &mut missing);
        for need in missing {
            self.take_denoiser(&mut MadeDenoiser::new(need, self.hz));
        }
    }

    /// Each strip's learned room in `s` given to its suppressors.
    pub(super) fn settle_denoisers(&mut self, s: &Settings) {
        let strips = self.chans.strips.iter_mut().take(s.channels.len());
        for (i, st) in strips.enumerate() {
            let c = &s.channels[s.lead_of(i)];
            st.nr.settle(Want::channel(c), &c.denoise_print);
        }
        for k in 0..BUS_STRIPS {
            let (Some(b), Some(st)) = (s.bus(k), self.bus_state_mut(k)) else {
                continue;
            };
            for side in &mut st.nr {
                side.settle(Want::bus(b), &b.denoise_print);
            }
        }
    }

    /// The low-delay suppressors of `strip`: both sides of a linked pair or a bus.
    fn learners(&mut self, strip: LearnStrip) -> [Option<&mut LowDelay>; 2] {
        match strip {
            LearnStrip::Channel(i) => {
                let s = self.settings.clone();
                let lead = s.lead_of(i);
                let sides = if s.channels.get(lead).is_some_and(|c| c.link) {
                    2
                } else {
                    1
                };
                let strips = self.chans.strips.iter_mut().skip(lead).take(sides);
                let mut of = strips.map(|st| st.nr.low_delay());
                [of.next().flatten(), of.next().flatten()]
            }
            LearnStrip::Bus(k) => match self.bus_state_mut(k) {
                Some(st) => st.nr.each_mut().map(Suppress::low_delay),
                None => [None, None],
            },
        }
    }

    /// The room is learned on `strip` from here on; refused where its low-delay kind isn't
    /// on, and on a channel that isn't in use.
    pub fn learn_start(&mut self, strip: LearnStrip) -> Result<(), &'static str> {
        let s = self.settings.clone();
        let want = match strip {
            LearnStrip::Channel(i) if i < s.channels.len() => {
                Want::channel(&s.channels[s.lead_of(i)])
            }
            LearnStrip::Channel(_) => return Err("no such channel"),
            LearnStrip::Bus(k) => Want::bus(s.bus(k).ok_or("no such bus")?),
        };
        if !want.low_delay() {
            return Err(NO_LOW_DELAY);
        }
        if matches!(strip, LearnStrip::Channel(i) if !self.active(i)) {
            return Err("noise learning: the channel is parked or has no input");
        }
        for d in self.learners(strip).into_iter().flatten() {
            d.learn_start();
        }
        Ok(())
    }

    /// The room as learned on `strip`: of two sides, the mean. Refused when it isn't
    /// learning, or heard too little yet (it goes on then).
    pub fn learn_stop(&mut self, strip: LearnStrip) -> Result<NoisePrint, &'static str> {
        let mut room = LearnRoom::new(self.hz);
        self.learn_stop_into(strip, &mut room)?;
        Ok(room.print())
    }

    /// [`Desk::learn_stop`] with what each side heard put into `room`, the print to be made
    /// from it elsewhere ([`LearnRoom::print`]): no memory is taken here.
    pub fn learn_stop_into(
        &mut self,
        strip: LearnStrip,
        room: &mut LearnRoom,
    ) -> Result<(), &'static str> {
        let mut sides = self.learners(strip);
        if !sides.iter().flatten().any(|d| d.learning()) {
            return Err("noise learning: it wasn't started on this strip");
        }
        let mut any = false;
        for (d, heard) in sides.iter_mut().flatten().zip(&mut room.0) {
            any |= d.learn_stop_into(heard);
        }
        if !any {
            return Err(TOO_SHORT);
        }
        // (A side that heard nothing.)
        for d in sides.into_iter().flatten() {
            d.learn_cancel();
        }
        Ok(())
    }

    /// Learning on `strip` given up, if it is under way.
    pub fn learn_cancel(&mut self, strip: LearnStrip) {
        for d in self.learners(strip).into_iter().flatten() {
            d.learn_cancel();
        }
    }

    /// Whether each strip learns the room now: the channels, then the bus strips.
    pub fn learning(&self) -> Vec<bool> {
        let mut learning = Vec::new();
        self.learning_into(&mut learning);
        learning
    }

    /// [`Desk::learning`] into a list made before.
    pub fn learning_into(&self, learning: &mut Vec<bool>) {
        let channels = self.chans.strips.iter().take(self.settings.channels.len());
        let buses = (0..BUS_STRIPS).map(|k| {
            let sides = self.bus_state(k).map(|st| &st.nr);
            sides.is_some_and(|nr| nr.iter().any(Suppress::learning))
        });
        learning.clear();
        learning.extend(channels.map(|st| st.nr.learning()).chain(buses));
    }

    fn take_denoiser(&mut self, made: &mut MadeDenoiser) {
        let nr = match made.need.whose {
            Whose::Channel(i) => self.chans.strips.get_mut(i).map(|st| &mut st.nr),
            Whose::Bus(k, side) => self.bus_state_mut(k).map(|st| &mut st.nr[side]),
        };
        if let Some(nr) = nr {
            nr.take(made);
        }
    }

    /// How late the channels in use (`active`) are for noise suppression now, in samples,
    /// all alike: as the slowest kind on, or still fading out, on any.
    pub(super) fn channels_late(&self, s: &Settings, active: impl Fn(usize) -> bool) -> usize {
        self.chans
            .strips
            .iter()
            // (Settings with fewer channels than the desk was made for: only those.)
            .take(s.channels.len())
            .enumerate()
            .filter(|(i, _)| active(*i))
            .map(|(i, st)| st.nr.needs(Want::channel(&s.channels[s.lead_of(i)])))
            .max()
            .unwrap_or(0)
    }

    /// How late the desk's channels are for their noise suppression now, in samples.
    pub fn denoise_latency(&self) -> usize {
        self.channels_late(&self.settings, |i| self.active(i))
    }

    /// How late bus channel `j` (the output patch's `bus:J` numbers) comes out for its own
    /// bus's noise suppression, in samples, as of the last block: besides the channels' and
    /// the plugins' ([`Desk::export_latency`]).
    pub fn export_bus_denoise(&self, j: usize) -> usize {
        (0..BUS_STRIPS)
            .find(|&k| bus_strip(k).1 == j & !1)
            .and_then(|k| {
                let want = Want::bus(self.settings.bus(k)?);
                Some(self.bus_state(k)?.nr[j & 1].late_now(want))
            })
            .unwrap_or(0)
    }

    /// How much later than it came in the desk's own processing makes each desk output's
    /// sound, in samples, as of the last block, into `late`: the channels' wait for their
    /// noise suppression, the plugins, and the bus's own noise suppression; for a matrix
    /// mix, the latest of its sources' too; and the outputs' last stage. Not the delays
    /// asked for (an output's, a channel's input's): those are meant.
    pub fn outputs_late(&self, late: &mut Vec<usize>) {
        let last = self.last_delay();
        let suppressed = self.denoise_latency();
        let (channels, buses) = self.export_latency();
        late.clear();
        late.extend((0..self.outputs).map(|o| {
            let tap = self.patching.patch.1.get(o).copied();
            last + match tap.unwrap_or(Tap::None) {
                Tap::Bus(j) => buses + self.export_bus_denoise(j) + self.sources_denoise(j),
                Tap::Pre(_) | Tap::Post(_) => channels,
                Tap::PreEq(_) | Tap::PostEq(_) => suppressed,
                Tap::Input(_) | Tap::In(_) | Tap::None => 0,
            }
        }));
    }

    /// How late bus channel `j` is for the noise suppression of the buses that feed it, a
    /// matrix mix's: the latest of its sources that are on.
    fn sources_denoise(&self, j: usize) -> usize {
        (0..MATRIX)
            .find(|&m| matrix_out(m) == j & !1)
            .and_then(|m| self.settings.matrix.get(m))
            .map_or(0, |m| {
                (m.sources.iter().take(MATRIX_SOURCES).enumerate())
                    .filter(|(_, from)| from.on)
                    .map(|(k, _)| self.export_bus_denoise(source_out(k) + (j & 1)))
                    .max()
                    .unwrap_or(0)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: u32 = 48_000;

    fn want(on: bool, kind: DenoiseKind, amount: f32) -> Want {
        Want { on, kind, amount }
    }

    /// A steady signal stays that through every switch, a channel's and a bus's: on, off,
    /// from one kind to the other, slowly and one a block (it was silent for 30 ms at each).
    #[test]
    fn a_switch_leaves_no_gap_and_no_step() {
        let mut room: Room = [vec![0.0; BLOCK], vec![0.0; BLOCK]];
        let off = want(false, DenoiseKind::Speech, 0.0);
        // (At amount 0 either kind gives the sound as it came.)
        let speech = want(true, DenoiseKind::Speech, 0.0);
        let low = want(true, DenoiseKind::LowDelay, 0.0);
        for alone in [false, true] {
            let mut nr = Suppress::with_line(HZ);
            let mut block = |nr: &mut Suppress, w: Want| {
                let mut x = vec![1.0f32; BLOCK];
                if alone {
                    nr.run_alone(&mut x, w, &mut room);
                } else {
                    let late = nr.needs(w);
                    nr.run(&mut x, w, late, &mut room);
                }
                x
            };
            for _ in 0..50 {
                block(&mut nr, off);
            }
            for blocks in [100, 1, 3] {
                for (n, w) in [off, low, off, speech, low, speech, off, low, speech, off]
                    .into_iter()
                    .enumerate()
                {
                    for b in 0..blocks {
                        for v in block(&mut nr, w) {
                            let at = (alone, blocks, n, b);
                            assert!((v - 1.0).abs() < 1e-3, "{at:?}: {v}");
                        }
                    }
                }
            }
        }
    }

    /// Turned off, it stops once it has faded out, and a bus's is in time again and at rest.
    #[test]
    fn off_it_does_nothing_once_faded_out() {
        let mut room: Room = [vec![0.0; BLOCK], vec![0.0; BLOCK]];
        let mut nr = Suppress::new(HZ);
        for kind in [DenoiseKind::Speech, DenoiseKind::LowDelay] {
            for on in [true, false] {
                for _ in 0..60 {
                    nr.run_alone(&mut [0.5; BLOCK], want(on, kind, 100.0), &mut room);
                }
                assert_eq!(nr.slots[slot_of(kind)].running, on, "{kind:?}");
                assert_eq!(nr.late, if on { denoise_latency(kind, HZ) } else { 0 });
            }
            assert_eq!(nr.heard, 0, "its line at rest");
            assert_eq!(nr.running_latency(), 0);
        }
    }

    /// The amount goes from one end to the other over 10 ms, not at once.
    #[test]
    fn an_amount_is_faded_to() {
        let mut share = 0.0;
        let mut last = 0.0f32;
        let mut n = 0;
        while share < 1.0 {
            let mut x = [0.0f32; 32];
            blend(&mut x, &[1.0; 32], &mut share, 1.0, 1.0 / ten_ms(HZ) as f32);
            for v in x {
                assert!(v - last < 0.0025, "from {last} to {v}");
                last = v;
            }
            n += x.len();
        }
        assert!((480..=544).contains(&n), "{n} samples");
        // There, it stays there.
        let mut x = [0.0f32; 32];
        blend(&mut x, &[0.25; 32], &mut share, 1.0, 0.1);
        assert_eq!(x, [0.25; 32]);
    }
}
